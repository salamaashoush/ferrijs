//! The compressors and decompressors, a piece at a time, after Node 27's
//! `src/node_zlib.cc`: how each says that it is done, wants more, or cannot go on.

use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Inflate, InflateError, InflateFlush, Status, Strategy};

/// `node_zlib_mode`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
  Deflate = 1,
  Inflate = 2,
  Gzip = 3,
  Gunzip = 4,
  DeflateRaw = 5,
  InflateRaw = 6,
  Unzip = 7,
  #[cfg(feature = "brotli")]
  BrotliDecode = 8,
  #[cfg(feature = "brotli")]
  BrotliEncode = 9,
  #[cfg(feature = "zstd")]
  ZstdCompress = 10,
  #[cfg(feature = "zstd")]
  ZstdDecompress = 11,
}

/// Which numbers a flush goes by.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
  Zlib,
  #[cfg(feature = "brotli")]
  Brotli,
  #[cfg(feature = "zstd")]
  Zstd,
}

impl Mode {
  /// Whether one of it can be kept for later. Brotli's cannot start over.
  pub fn can_wait(self) -> bool {
    match self {
      #[cfg(feature = "brotli")]
      Self::BrotliDecode | Self::BrotliEncode => false,
      _ => true,
    }
  }

  pub fn family(self) -> Family {
    match self {
      #[cfg(feature = "brotli")]
      Self::BrotliDecode | Self::BrotliEncode => Family::Brotli,
      #[cfg(feature = "zstd")]
      Self::ZstdCompress | Self::ZstdDecompress => Family::Zstd,
      _ => Family::Zlib,
    }
  }
}

impl Family {
  /// Nothing, the end, and as much as can be had without ending.
  pub fn flushes(self) -> [i32; 3] {
    match self {
      Self::Zlib => [0, 4, 3],
      #[cfg(feature = "brotli")]
      Self::Brotli => [0, 2, 1],
      #[cfg(feature = "zstd")]
      Self::Zstd => [0, 2, 1],
    }
  }

  pub fn last_flush(self) -> i32 {
    match self {
      Self::Zlib => 5,
      #[cfg(feature = "brotli")]
      Self::Brotli => 3,
      #[cfg(feature = "zstd")]
      Self::Zstd => 2,
    }
  }
}

/// How a compressor is set up. What the mode has no use for is not looked at.
#[derive(Clone)]
pub(crate) struct Setup {
  pub mode: Mode,
  pub window: i32,
  pub level: i32,
  pub memory: i32,
  pub strategy: i32,
  /// Of brotli and zstd, by number.
  #[cfg(any(feature = "brotli", feature = "zstd"))]
  pub params: Vec<(u32, u32)>,
  /// How much there will be, where that was said.
  #[cfg(feature = "zstd")]
  pub size: Option<u64>,
  pub dictionary: Vec<u8>,
  /// Whether anything after the end is wrong, another member of an archive too.
  pub strict: bool,
}

impl Setup {
  pub fn new(mode: Mode) -> Self {
    Self {
      mode,
      window: 15,
      level: -1,
      memory: 8,
      strategy: 0,
      #[cfg(any(feature = "brotli", feature = "zstd"))]
      params: Vec::new(),
      #[cfg(feature = "zstd")]
      size: None,
      dictionary: Vec::new(),
      strict: false,
    }
  }
}

/// Why it cannot go on, as Node says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fault {
  pub message: String,
  pub number: i32,
  pub code: String,
}

impl Fault {
  fn new(message: &str, number: i32, code: &str) -> Self {
    Self {
      message: message.to_owned(),
      number,
      code: code.to_owned(),
    }
  }

  fn cut_short() -> Self {
    Self::new("unexpected end of file", -5, "Z_BUF_ERROR")
  }

  #[cfg(feature = "zstd")]
  fn no_such_parameter() -> Self {
    Self::new("Setting parameter failed", 0, "ERR_ZLIB_INITIALIZATION_FAILED")
  }

  #[cfg(any(feature = "brotli", feature = "zstd"))]
  fn not_set_up() -> Self {
    Self::new("Initialization failed", 0, "ERR_ZLIB_INITIALIZATION_FAILED")
  }
}

#[cfg(feature = "brotli")]
type Brotli = brotli::enc::encode::BrotliEncoderStateStruct<brotli::enc::StandardAlloc>;
#[cfg(feature = "brotli")]
type Unbrotli = brotli::BrotliState<brotli::enc::StandardAlloc, brotli::enc::StandardAlloc, brotli::enc::StandardAlloc>;

enum Coder {
  Deflate(Deflate),
  Inflate(Inflate),
  #[cfg(feature = "brotli")]
  Brotli(Box<Brotli>),
  #[cfg(feature = "brotli")]
  Unbrotli(Box<Unbrotli>),
  #[cfg(feature = "zstd")]
  /// And whether there is anything in the frame it is at, or no frame yet.
  Zstd(zstd::zstd_safe::CCtx<'static>, bool),
  #[cfg(feature = "zstd")]
  /// And whether the frame it is at has more to come.
  Unzstd(zstd::zstd_safe::DCtx<'static>, bool),
}

pub(crate) struct Engine {
  setup: Setup,
  coder: Coder,
  /// How much of what a gzip member begins with has been seen, for one that may be
  /// something else.
  magic: usize,
  is_gzip: bool,
  /// How much there has been, in bytes.
  #[cfg(feature = "zstd")]
  seen: u64,
}

/// What came of a piece: how much of it was taken, and how much was given for it.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Moved {
  pub taken: usize,
  pub given: usize,
}

impl Engine {
  pub fn new(setup: Setup) -> Result<Self, Fault> {
    let coder = Self::coder(&setup)?;
    Ok(Self {
      is_gzip: setup.mode == Mode::Gunzip,
      magic: 0,
      #[cfg(feature = "zstd")]
      seen: 0,
      setup,
      coder,
    })
  }

  pub fn family(&self) -> Family {
    self.setup.mode.family()
  }

  /// From the start, for another stream.
  pub fn reset(&mut self) -> Result<(), Fault> {
    match &mut self.coder {
      // What it works with is the larger part of it, and can stay.
      Coder::Deflate(deflate) if self.setup.dictionary.is_empty() => deflate.reset(),
      // It knows of no window but the largest, and of no other header.
      Coder::Inflate(inflate)
        if self.setup.dictionary.is_empty()
          && self.setup.window == 15
          && matches!(self.setup.mode, Mode::Inflate | Mode::InflateRaw) =>
      {
        inflate.reset(self.setup.mode == Mode::Inflate);
      },
      coder => *coder = Self::coder(&self.setup)?,
    }
    self.is_gzip = self.setup.mode == Mode::Gunzip;
    self.magic = 0;
    #[cfg(feature = "zstd")]
    {
      self.seen = 0;
    }
    Ok(())
  }

  fn coder(setup: &Setup) -> Result<Coder, Fault> {
    let window = setup.window;
    Ok(match setup.mode {
      Mode::Deflate | Mode::Gzip | Mode::DeflateRaw => {
        let config = DeflateConfig {
          level: setup.level,
          window_bits: match setup.mode {
            Mode::Gzip => window + 16,
            // A raw stream has nowhere to say that its window became the next one.
            Mode::DeflateRaw => -window.max(9),
            _ => window,
          },
          mem_level: setup.memory,
          strategy: strategy(setup.strategy),
          ..DeflateConfig::new(setup.level)
        };
        let mut deflate = Deflate::new_with_config(config);
        if !setup.dictionary.is_empty() && setup.mode != Mode::Gzip {
          let set = deflate.set_dictionary(&setup.dictionary);
          set.map_err(|_| Fault::new("Failed to set dictionary", -2, "Z_STREAM_ERROR"))?;
        }
        Coder::Deflate(deflate)
      },
      Mode::Inflate | Mode::Gunzip | Mode::Unzip | Mode::InflateRaw => {
        let window = u8::try_from(window).unwrap_or(15);
        let mut inflate = match setup.mode {
          Mode::Inflate => Inflate::new(true, window),
          Mode::Gunzip => Inflate::new(true, window + 16),
          Mode::Unzip => Inflate::new(true, window + 32),
          _ => Inflate::new(false, window),
        };
        // A raw stream does not ask for its dictionary.
        if setup.mode == Mode::InflateRaw && !setup.dictionary.is_empty() {
          let set = inflate.set_dictionary(&setup.dictionary);
          set.map_err(|_| Fault::new("Failed to set dictionary", -2, "Z_STREAM_ERROR"))?;
        }
        Coder::Inflate(inflate)
      },
      #[cfg(feature = "brotli")]
      Mode::BrotliEncode => Coder::Brotli(brotli_encoder(setup)?),
      #[cfg(feature = "brotli")]
      Mode::BrotliDecode => {
        use brotli::enc::StandardAlloc;
        let alloc = StandardAlloc::default;
        let mut state = if setup.dictionary.is_empty() {
          brotli::BrotliState::new(alloc(), alloc(), alloc())
        } else {
          let dictionary = setup.dictionary.clone().into();
          brotli::BrotliState::new_with_custom_dictionary(alloc(), alloc(), alloc(), dictionary)
        };
        state.large_window = setup.params.contains(&(1, 1));
        Coder::Unbrotli(Box::new(state))
      },
      #[cfg(feature = "zstd")]
      Mode::ZstdCompress => Coder::Zstd(zstd_encoder(setup)?, true),
      #[cfg(feature = "zstd")]
      Mode::ZstdDecompress => {
        use zstd::zstd_safe::{DCtx, DParameter};
        let mut context = DCtx::try_create().ok_or_else(Fault::not_set_up)?;
        for (name, value) in &setup.params {
          let set = match name {
            100 => context.set_parameter(DParameter::WindowLogMax(*value)),
            _ => return Err(Fault::no_such_parameter()),
          };
          set.map_err(|_| Fault::no_such_parameter())?;
        }
        if !setup.dictionary.is_empty() {
          context.load_dictionary(&setup.dictionary).map_err(zstd_fault)?;
        }
        Coder::Unzstd(context, true)
      },
    })
  }

  /// Another level from here on, once what came before is flushed.
  pub fn set_level(&mut self, level: i32) {
    self.setup.level = level;
    if let Coder::Deflate(deflate) = &mut self.coder {
      let _ = deflate.set_level(level);
    }
  }

  /// Take what can be taken of `input` and give what that comes to, as far as there
  /// is room in `out`.
  pub fn run(&mut self, input: &[u8], out: &mut [u8], flush: i32) -> Result<Moved, Fault> {
    let is_last = flush == self.setup.mode.family().flushes()[1];
    match &mut self.coder {
      Coder::Deflate(deflate) => {
        let (taken, given) = (deflate.total_in(), deflate.total_out());
        let how = DeflateFlush::try_from(flush).unwrap_or(DeflateFlush::NoFlush);
        let status = deflate.compress(input, out, how);
        let moved = Moved {
          taken: count(deflate.total_in() - taken),
          given: count(deflate.total_out() - given),
        };
        match status {
          Ok(Status::StreamEnd) => Ok(moved),
          Ok(_) if is_last && moved.given < out.len() => Err(Fault::cut_short()),
          Ok(_) => Ok(moved),
          Err(_) => {
            let message = deflate.error_message().unwrap_or("Zlib error");
            Err(Fault::new(message, -2, "Z_STREAM_ERROR"))
          },
        }
      },
      Coder::Inflate(_) => self.inflate(input, out, flush, is_last),
      #[cfg(feature = "brotli")]
      Coder::Brotli(state) => {
        use brotli::enc::encode::BrotliEncoderOperation as Operation;
        let operation = match flush {
          0 => Operation::BROTLI_OPERATION_PROCESS,
          1 => Operation::BROTLI_OPERATION_FLUSH,
          2 => Operation::BROTLI_OPERATION_FINISH,
          _ => Operation::BROTLI_OPERATION_EMIT_METADATA,
        };
        let (mut left, mut room, mut moved) = (input.len(), out.len(), Moved::default());
        let done = state.compress_stream(
          operation,
          &mut left,
          input,
          &mut moved.taken,
          &mut room,
          out,
          &mut moved.given,
          &mut None,
          &mut |_, _, _, _| (),
        );
        if done {
          Ok(moved)
        } else {
          Err(Fault::new("Compression failed", -2, "ERR_BROTLI_COMPRESSION_FAILED"))
        }
      },
      #[cfg(feature = "brotli")]
      Coder::Unbrotli(state) => {
        use brotli::BrotliResult;
        let (mut left, mut room, mut moved) = (input.len(), out.len(), Moved::default());
        let result = brotli::BrotliDecompressStream(
          &mut left,
          &mut moved.taken,
          input,
          &mut room,
          &mut moved.given,
          out,
          &mut 0,
          state,
        );
        match result {
          BrotliResult::ResultFailure => {
            let name = format!("{:?}", state.error_code);
            let code = format!("ERR_{}", name.trim_start_matches("BROTLI_DECODER"));
            #[allow(clippy::cast_possible_wrap)] // A small number, below zero.
            let number = state.error_code as i32;
            Err(Fault::new("Decompression failed", number, &code))
          },
          BrotliResult::NeedsMoreInput if is_last && room > 0 => Err(Fault::cut_short()),
          _ => Ok(moved),
        }
      },
      #[cfg(feature = "zstd")]
      Coder::Zstd(context, is_within) => {
        use zstd::zstd_safe::zstd_sys::ZSTD_EndDirective as End;
        use zstd::zstd_safe::{InBuffer, OutBuffer};
        // Nothing more after a frame is not another one.
        if input.is_empty() && !*is_within {
          return Ok(Moved::default());
        }
        let how = match flush {
          0 => End::ZSTD_e_continue,
          1 => End::ZSTD_e_flush,
          _ => End::ZSTD_e_end,
        };
        let room = out.len();
        let (mut from, mut to) = (InBuffer::around(input), OutBuffer::around(out));
        let result = context.compress_stream2(&mut to, &mut from, how);
        let moved = Moved {
          taken: from.pos(),
          given: to.pos(),
        };
        result.map_err(zstd_fault)?;
        self.seen += moved.taken as u64;
        *is_within = !is_last || moved.given == room;
        // Told in advance how much there would be, and wrongly.
        if is_last && moved.given < room && self.setup.size.is_some_and(|size| size != self.seen) {
          return Err(zstd_fault(72usize.wrapping_neg()));
        }
        Ok(moved)
      },
      #[cfg(feature = "zstd")]
      Coder::Unzstd(context, is_within) => {
        use zstd::zstd_safe::{InBuffer, OutBuffer};
        let room = out.len();
        let mut moved = Moved::default();
        // Asked once more after a frame, it would wait for another.
        if input.is_empty() && !*is_within {
          return Ok(moved);
        }
        loop {
          let (mut from, mut to) = (
            InBuffer::around(&input[moved.taken..]),
            OutBuffer::around(&mut out[moved.given..]),
          );
          let left = context.decompress_stream(&mut to, &mut from).map_err(zstd_fault)?;
          moved.taken += from.pos();
          moved.given += to.pos();
          *is_within = left != 0;
          // Another frame may follow the one that has ended.
          let goes_on = left == 0 && moved.taken < input.len() && moved.given < room;
          if !goes_on || !is_zstd(&input[moved.taken..]) {
            return if left != 0 && is_last && moved.given < room {
              Err(Fault::cut_short())
            } else {
              Ok(moved)
            };
          }
        }
      },
    }
  }

  fn inflate(&mut self, input: &[u8], out: &mut [u8], flush: i32, is_last: bool) -> Result<Moved, Fault> {
    if self.setup.mode == Mode::Unzip && self.magic < 2 {
      for byte in input.iter().take(2 - self.magic) {
        if *byte == [0x1f, 0x8b][self.magic] {
          self.magic += 1;
          self.is_gzip = self.magic == 2;
        } else {
          self.magic = 2;
          break;
        }
      }
    }
    let how = match flush {
      4 => InflateFlush::Finish,
      5 => InflateFlush::Block,
      0 => InflateFlush::NoFlush,
      _ => InflateFlush::SyncFlush,
    };
    let window = u8::try_from(self.setup.window).unwrap_or(15);
    let mut moved = Moved::default();
    loop {
      let Coder::Inflate(inflate) = &mut self.coder else {
        return Ok(moved);
      };
      let (taken, given) = (inflate.total_in(), inflate.total_out());
      let status = inflate.decompress(&input[moved.taken..], &mut out[moved.given..], how);
      moved.taken += count(inflate.total_in() - taken);
      moved.given += count(inflate.total_out() - given);
      let has_room = moved.given < out.len();
      match status {
        Ok(Status::StreamEnd) => {
          // Another member of the archive, unless it is what fills up a block.
          let next = input.get(moved.taken).copied().unwrap_or(0);
          if !self.is_gzip || next == 0 || self.setup.strict {
            return Ok(moved);
          }
          self.coder = Coder::Inflate(Inflate::new(true, window + 16));
        },
        Ok(_) if is_last && has_room => return Err(Fault::cut_short()),
        Ok(_) => return Ok(moved),
        Err(InflateError::NeedDict { .. }) => {
          if self.setup.dictionary.is_empty() {
            return Err(Fault::new("Missing dictionary", 2, "Z_NEED_DICT"));
          }
          let set = inflate.set_dictionary(&self.setup.dictionary);
          set.map_err(|_| Fault::new("Bad dictionary", 2, "Z_NEED_DICT"))?;
        },
        Err(InflateError::MemError) => {
          return Err(Fault::new("insufficient memory", -4, "Z_MEM_ERROR"));
        },
        Err(error) => {
          let message = inflate.error_message().unwrap_or("Zlib error");
          let (number, code) = if error == InflateError::StreamError {
            (-2, "Z_STREAM_ERROR")
          } else {
            (-3, "Z_DATA_ERROR")
          };
          return Err(Fault::new(message, number, code));
        },
      }
    }
  }
}

fn count(moved: u64) -> usize {
  usize::try_from(moved).unwrap_or(usize::MAX)
}

fn strategy(number: i32) -> Strategy {
  match number {
    1 => Strategy::Filtered,
    2 => Strategy::HuffmanOnly,
    3 => Strategy::Rle,
    4 => Strategy::Fixed,
    _ => Strategy::Default,
  }
}

#[cfg(feature = "brotli")]
fn brotli_encoder(setup: &Setup) -> Result<Box<Brotli>, Fault> {
  use brotli::enc::encode::BrotliEncoderParameter as Parameter;
  use brotli::enc::encode::BrotliEncoderStateStruct;
  let mut state = BrotliEncoderStateStruct::new(brotli::enc::StandardAlloc::default());
  let usual = [(1, 11), (2, 22)];
  for (name, value) in usual.iter().chain(&setup.params) {
    let parameter = match name {
      0 => Parameter::BROTLI_PARAM_MODE,
      1 => Parameter::BROTLI_PARAM_QUALITY,
      2 => Parameter::BROTLI_PARAM_LGWIN,
      3 => Parameter::BROTLI_PARAM_LGBLOCK,
      4 => Parameter::BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING,
      5 => Parameter::BROTLI_PARAM_SIZE_HINT,
      6 => Parameter::BROTLI_PARAM_LARGE_WINDOW,
      // How distances are coded, which this encoder settles for itself.
      _ => continue,
    };
    if !state.set_parameter(parameter, *value) {
      return Err(Fault::not_set_up());
    }
  }
  if !setup.dictionary.is_empty() {
    state.set_custom_dictionary(setup.dictionary.len(), &setup.dictionary);
  }
  Ok(Box::new(state))
}

#[cfg(feature = "zstd")]
fn zstd_encoder(setup: &Setup) -> Result<zstd::zstd_safe::CCtx<'static>, Fault> {
  use zstd::zstd_safe::{CCtx, CParameter as Parameter, Strategy as Way};
  let mut context = CCtx::try_create().ok_or_else(Fault::not_set_up)?;
  for (name, value) in &setup.params {
    let (value, is_on) = (*value, *value != 0);
    let parameter = match name {
      100 => Parameter::CompressionLevel(value.cast_signed()),
      101 => Parameter::WindowLog(value),
      102 => Parameter::HashLog(value),
      103 => Parameter::ChainLog(value),
      104 => Parameter::SearchLog(value),
      105 => Parameter::MinMatch(value),
      106 => Parameter::TargetLength(value),
      107 => Parameter::Strategy(match value {
        1 => Way::ZSTD_fast,
        2 => Way::ZSTD_dfast,
        3 => Way::ZSTD_greedy,
        4 => Way::ZSTD_lazy,
        5 => Way::ZSTD_lazy2,
        6 => Way::ZSTD_btlazy2,
        7 => Way::ZSTD_btopt,
        8 => Way::ZSTD_btultra,
        9 => Way::ZSTD_btultra2,
        _ => return Err(Fault::no_such_parameter()),
      }),
      160 => Parameter::EnableLongDistanceMatching(is_on),
      161 => Parameter::LdmHashLog(value),
      162 => Parameter::LdmMinMatch(value),
      163 => Parameter::LdmBucketSizeLog(value),
      164 => Parameter::LdmHashRateLog(value),
      200 => Parameter::ContentSizeFlag(is_on),
      201 => Parameter::ChecksumFlag(is_on),
      202 => Parameter::DictIdFlag(is_on),
      // It is built without threads of its own, and makes the same of it with one.
      400..=402 => continue,
      _ => return Err(Fault::no_such_parameter()),
    };
    context
      .set_parameter(parameter)
      .map_err(|_| Fault::no_such_parameter())?;
  }
  if !setup.dictionary.is_empty() {
    context.load_dictionary(&setup.dictionary).map_err(zstd_fault)?;
  }
  if setup.size.is_some() {
    context.set_pledged_src_size(setup.size).map_err(zstd_fault)?;
  }
  Ok(context)
}

/// Whether a frame of zstd begins here: one of data, or one to be skipped.
#[cfg(feature = "zstd")]
fn is_zstd(input: &[u8]) -> bool {
  let is_one = |magic: [u8; 4]| magic.iter().zip(input).all(|(one, other)| one == other);
  is_one([0x28, 0xb5, 0x2f, 0xfd]) || (input[0] & 0xf0 == 0x50 && is_one([input[0], 0x2a, 0x4d, 0x18]))
}

/// The names that zstd's errors go by, with their numbers.
#[cfg(feature = "zstd")]
pub(crate) const ZSTD_ERRORS: &[(&str, i32)] = &[
  ("ZSTD_error_no_error", 0),
  ("ZSTD_error_GENERIC", 1),
  ("ZSTD_error_prefix_unknown", 10),
  ("ZSTD_error_version_unsupported", 12),
  ("ZSTD_error_frameParameter_unsupported", 14),
  ("ZSTD_error_frameParameter_windowTooLarge", 16),
  ("ZSTD_error_corruption_detected", 20),
  ("ZSTD_error_checksum_wrong", 22),
  ("ZSTD_error_literals_headerWrong", 24),
  ("ZSTD_error_dictionary_corrupted", 30),
  ("ZSTD_error_dictionary_wrong", 32),
  ("ZSTD_error_dictionaryCreation_failed", 34),
  ("ZSTD_error_parameter_unsupported", 40),
  ("ZSTD_error_parameter_combination_unsupported", 41),
  ("ZSTD_error_parameter_outOfBound", 42),
  ("ZSTD_error_tableLog_tooLarge", 44),
  ("ZSTD_error_maxSymbolValue_tooLarge", 46),
  ("ZSTD_error_maxSymbolValue_tooSmall", 48),
  ("ZSTD_error_stabilityCondition_notRespected", 50),
  ("ZSTD_error_stage_wrong", 60),
  ("ZSTD_error_init_missing", 62),
  ("ZSTD_error_memory_allocation", 64),
  ("ZSTD_error_workSpace_tooSmall", 66),
  ("ZSTD_error_dstSize_tooSmall", 70),
  ("ZSTD_error_srcSize_wrong", 72),
  ("ZSTD_error_dstBuffer_null", 74),
  ("ZSTD_error_noForwardProgress_destFull", 80),
  ("ZSTD_error_noForwardProgress_inputEmpty", 82),
];

#[cfg(feature = "zstd")]
fn zstd_fault(code: usize) -> Fault {
  let number = i32::try_from(code.wrapping_neg()).unwrap_or(1);
  let known = ZSTD_ERRORS.iter().find(|(_, own)| *own == number);
  let name = known.map_or("ZSTD_error_GENERIC", |(name, _)| *name);
  Fault::new(zstd::zstd_safe::get_error_name(code), number, name)
}

/// CRC-32C, by eight tables: each byte of a word has its own.
pub(crate) fn crc32c(start: u32, bytes: &[u8]) -> u32 {
  const TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
      let mut value = byte as u32;
      let mut bit = 0;
      while bit < 8 {
        value = if value & 1 == 1 {
          value >> 1 ^ 0x82f6_3b78
        } else {
          value >> 1
        };
        bit += 1;
      }
      tables[0][byte] = value;
      byte += 1;
    }
    let mut table = 1;
    while table < 8 {
      let mut byte = 0;
      while byte < 256 {
        let before = tables[table - 1][byte];
        tables[table][byte] = before >> 8 ^ tables[0][(before & 0xff) as usize];
        byte += 1;
      }
      table += 1;
    }
    tables
  };
  let mut value = !start;
  let (words, rest) = bytes.as_chunks::<8>();
  for word in words {
    let mixed = (u64::from_le_bytes(*word) ^ u64::from(value)).to_le_bytes();
    value = (0..8).fold(0, |sum, at| sum ^ TABLES[7 - at][usize::from(mixed[at])]);
  }
  for byte in rest {
    value = value >> 8 ^ TABLES[0][usize::from(value.to_le_bytes()[0] ^ byte)];
  }
  !value
}

/// What a gzip file of the plainest kind holds, by an engine for raw streams: that can be
/// used again, where one that reads the header itself cannot. `None` for anything that is
/// out of the ordinary, which is then read the long way.
pub(crate) fn plain_gzip(raw: &mut Engine, input: &[u8], most: usize, room: &mut Vec<u8>) -> Option<Vec<u8>> {
  let body = input.strip_prefix(&[0x1f, 0x8b, 8, 0])?.get(6..)?;
  let (out, taken) = all_with(raw, body, most, 4, room).ok()??;
  let (sum, size) = (zlib_rs::crc32::crc32(0, &out), u32::try_from(out.len()).ok()?);
  let end = [sum.to_le_bytes(), size.to_le_bytes()].concat();
  (body.get(taken..)? == end).then_some(out)
}

/// Everything `input` comes to, and how much of it that took. `None` once it is more
/// than `most`. It goes through `room`, of which there is some afterwards.
pub(crate) fn all_with(
  engine: &mut Engine,
  input: &[u8],
  most: usize,
  flush: i32,
  room: &mut Vec<u8>,
) -> Result<Option<(Vec<u8>, usize)>, Fault> {
  let limit = most.saturating_add(1);
  if room.is_empty() {
    room.resize(16 * 1024, 0);
  }
  let first = room.len().min(limit);
  let mut moved = engine.run(input, &mut room[..first], flush)?;
  let (mut taken, mut given) = (moved.taken, moved.given);
  if given < first {
    return Ok((given <= most).then(|| (room[..given].to_vec(), taken)));
  }
  let mut out = room[..first].to_vec();
  while given == out.len() {
    if given > most {
      return Ok(None);
    }
    let more = (out.len() * 2).max(input.len() / 2).min(limit) - out.len();
    let room = out.try_reserve_exact(more);
    room.map_err(|_| Fault::new("insufficient memory", -4, "Z_MEM_ERROR"))?;
    out.resize(out.len() + more, 0);
    moved = engine.run(&input[taken..], &mut out[given..], flush)?;
    taken += moved.taken;
    given += moved.given;
  }
  out.truncate(given);
  Ok((given <= most).then_some((out, taken)))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn modes() -> Vec<(Mode, Mode)> {
    vec![
      (Mode::Deflate, Mode::Inflate),
      (Mode::Gzip, Mode::Gunzip),
      (Mode::DeflateRaw, Mode::InflateRaw),
      (Mode::Deflate, Mode::Unzip),
      (Mode::Gzip, Mode::Unzip),
      #[cfg(feature = "brotli")]
      (Mode::BrotliEncode, Mode::BrotliDecode),
      #[cfg(feature = "zstd")]
      (Mode::ZstdCompress, Mode::ZstdDecompress),
    ]
  }

  #[test]
  fn what_goes_in_comes_out_however_it_is_cut() {
    let message: Vec<u8> = (0..60_000u32).flat_map(|n| (n / 7).to_le_bytes()).collect();
    for (forth, back) in modes() {
      for (cut, room) in [(message.len(), 1 << 20), (777, 64), (1, 4096)] {
        let message = if cut == 1 { &message[..5000] } else { &message };
        let run = |mode: Mode, input: &[u8]| {
          let mut engine = Engine::new(Setup::new(mode)).expect("engine");
          let [none, end, _] = mode.family().flushes();
          let mut out = Vec::new();
          let mut piece = vec![0; room];
          let parts: Vec<&[u8]> = input.chunks(cut).chain([&[][..]]).collect();
          for (at, part) in parts.iter().enumerate() {
            let flush = if at + 1 == parts.len() { end } else { none };
            let mut taken = 0;
            loop {
              let moved = engine
                .run(&part[taken..], &mut piece, flush)
                .unwrap_or_else(|fault| panic!("{mode:?} {cut} {room} at {at}: {fault:?}"));
              taken += moved.taken;
              out.extend_from_slice(&piece[..moved.given]);
              if moved.given < room {
                break;
              }
            }
            assert_eq!(taken, part.len());
          }
          out
        };
        let packed = run(forth, message);
        assert!(packed.len() < message.len(), "{forth:?}");
        assert_eq!(run(back, &packed), message, "{back:?} {cut} {room}");
      }
    }
  }

  #[test]
  fn output_that_is_too_long_is_given_up_early() {
    for (forth, back) in modes() {
      let pack = |mode| Engine::new(Setup::new(mode)).expect("engine");
      let packed = all_with(
        &mut pack(forth),
        &vec![0; 1 << 20],
        usize::MAX,
        forth.family().flushes()[1],
        &mut Vec::new(),
      )
      .expect("packed")
      .expect("fits")
      .0;
      assert_eq!(
        all_with(
          &mut pack(back),
          &packed,
          (1 << 20) - 1,
          back.family().flushes()[1],
          &mut Vec::new()
        ),
        Ok(None)
      );
      let whole = all_with(
        &mut pack(back),
        &packed,
        1 << 20,
        back.family().flushes()[1],
        &mut Vec::new(),
      )
      .expect("unpacked")
      .expect("fits");
      assert_eq!(whole.0.len(), 1 << 20);
    }
  }

  #[test]
  fn crc32c_is_that_of_rfc_3720() {
    assert_eq!(crc32c(0, b"123456789"), 0xe306_9283);
    assert_eq!(crc32c(crc32c(0, b"1234567"), b"89"), 0xe306_9283);
    assert_eq!(crc32c(0, &[0; 32]), 0x8a91_36aa);
  }
}
