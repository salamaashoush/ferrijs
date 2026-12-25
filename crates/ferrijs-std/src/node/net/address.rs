//! `net.SocketAddress` and `net.BlockList`.

use std::cell::RefCell;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::rc::Rc;

use rquickjs::class::Trace;
use rquickjs::function::Opt;
use rquickjs::{Array, Class, Ctx, JsLifetime, Object, Result, Value};

use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::literal::Literal as _;

/// The text of an address, whose zone names an interface: `IpAddr` has no place
/// for that.
pub(in crate::node) fn parse_ip(text: &str) -> Option<IpAddr> {
  match text.split_once('%') {
    Some((address, zone))
      if !zone.is_empty() && zone.chars().all(|c| c.is_ascii_alphanumeric() || "-.:".contains(c)) =>
    {
      address.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
    },
    Some(_) => None,
    None => text.parse().ok(),
  }
}

/// A port, as a number or its text.
pub(super) fn port(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<u16> {
  let number = if value.is_string() {
    let text = text_of(value)?;
    let text = text.trim();
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"));
    match hex {
      Some(hex) => u32::from_str_radix(hex, 16).ok().map(f64::from),
      None => text.parse().ok(),
    }
  } else {
    value.as_number()
  };
  match number {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked to be one.
    Some(number) if number.fract() == 0.0 && (0.0..=65535.0).contains(&number) => Ok(number as u16),
    _ => {
      let shown = crate::node::path::received(ctx, value);
      let message = format!("{name} should be >= 0 and < 65536. Received {shown}.");
      Err(coded(ctx, "RangeError", "ERR_SOCKET_BAD_PORT", &message))
    },
  }
}

fn invalid(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_INVALID_ADDRESS", "Invalid socket address")
}

/// `ipv4` or `ipv6`, in any case: whether it is the first.
fn is_v4(ctx: &Ctx<'_>, family: &Value<'_>, name: &str) -> Result<bool> {
  let text = if family.is_string() {
    text_of(family)?.to_lowercase()
  } else {
    String::new()
  };
  match text.as_str() {
    "ipv4" => Ok(true),
    "ipv6" => Ok(false),
    _ => Err(check::invalid_value(ctx, "TypeError", name, family, "is invalid")),
  }
}

#[rquickjs::class]
#[derive(Trace, JsLifetime, Clone)]
pub struct SocketAddress {
  #[qjs(skip_trace)]
  ip: IpAddr,
  port: u16,
  flowlabel: u32,
}

#[rquickjs::methods(rename_all = "camelCase")]
impl SocketAddress {
  #[qjs(constructor)]
  pub fn new<'js>(ctx: Ctx<'js>, options: Opt<Value<'js>>) -> Result<Self> {
    let undefined = Value::new_undefined(ctx.clone());
    let options = check::options(&ctx, &options.0.unwrap_or(undefined.clone()), "options")?;
    let read = |name: &str| match &options {
      Some(options) => options.get::<_, Value<'js>>(name),
      None => Ok(undefined.clone()),
    };
    let family = read("family")?;
    let v4 = family.is_undefined() || is_v4(&ctx, &family, "options.family")?;
    let address = read("address")?;
    let ip = if address.is_undefined() {
      if v4 {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
      } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
      }
    } else {
      check::string(&ctx, &address, "options.address")?;
      let ip = parse_ip(&text_of(&address)?);
      ip.filter(|ip| ip.is_ipv4() == v4).ok_or_else(|| invalid(&ctx))?
    };
    let number = read("port")?;
    let port = if number.is_undefined() {
      0
    } else {
      port(&ctx, &number, "options.port")?
    };
    let label = read("flowlabel")?;
    let flowlabel = if label.is_undefined() {
      0.0
    } else {
      check::between(&ctx, &label, "options.flowlabel", 0.0, 1_048_575.0)?
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Of twenty bits.
    let flowlabel = flowlabel as u32;
    Ok(Self { ip, port, flowlabel })
  }

  #[qjs(get, configurable)]
  pub fn address(&self) -> String {
    self.ip.to_string()
  }

  #[qjs(get, configurable)]
  pub fn port(&self) -> u16 {
    self.port
  }

  #[qjs(get, configurable)]
  pub fn family(&self) -> &'static str {
    if self.ip.is_ipv4() { "ipv4" } else { "ipv6" }
  }

  #[qjs(get, configurable)]
  pub fn flowlabel(&self) -> u32 {
    self.flowlabel
  }

  #[qjs(rename = "toJSON")]
  pub fn to_json<'js>(&self, ctx: Ctx<'js>) -> Result<Object<'js>> {
    let shown = Object::new(ctx)?;
    shown.write("address", self.address())?;
    shown.write("port", self.port)?;
    shown.write("family", self.family())?;
    shown.write("flowlabel", self.flowlabel)?;
    Ok(shown)
  }

  #[qjs(static)]
  pub fn is_socket_address(value: Value<'_>) -> bool {
    Class::<Self>::from_value(&value).is_ok()
  }

  /// `host:port`, or `undefined` for what is none.
  #[qjs(static)]
  pub fn parse(ctx: Ctx<'_>, input: Value<'_>) -> Result<Option<Self>> {
    check::string(&ctx, &input, "input")?;
    let read = url::Url::parse(&format!("http://{}", text_of(&input)?)).ok();
    Ok(read.and_then(|url| {
      let ip = match url.host()? {
        url::Host::Ipv4(ip) => IpAddr::V4(ip),
        url::Host::Ipv6(ip) => IpAddr::V6(ip),
        url::Host::Domain(_) => return None,
      };
      Some(Self {
        ip,
        port: url.port().unwrap_or(0),
        flowlabel: 0,
      })
    }))
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
  Address(IpAddr),
  Range(IpAddr, IpAddr),
  Subnet(IpAddr, u8),
}

fn bits(ip: IpAddr) -> u128 {
  match ip {
    IpAddr::V4(ip) => u128::from(ip.to_bits()),
    IpAddr::V6(ip) => ip.to_bits(),
  }
}

impl Rule {
  fn has(self, ip: IpAddr) -> bool {
    match self {
      Self::Address(own) => own == ip,
      Self::Range(from, to) => from.is_ipv4() == ip.is_ipv4() && (bits(from)..=bits(to)).contains(&bits(ip)),
      Self::Subnet(network, prefix) => {
        let size = if network.is_ipv4() { 32 } else { 128 };
        let free = u32::from(size - prefix);
        let same = |ip| bits(ip).checked_shr(free).unwrap_or(0);
        network.is_ipv4() == ip.is_ipv4() && same(network) == same(ip)
      },
    }
  }

  fn shown(self) -> String {
    let family = |ip: IpAddr| if ip.is_ipv4() { "IPv4" } else { "IPv6" };
    match self {
      Self::Address(ip) => format!("Address: {} {ip}", family(ip)),
      Self::Range(from, to) => format!("Range: {} {from}-{to}", family(from)),
      Self::Subnet(network, prefix) => format!("Subnet: {} {network}/{prefix}", family(network)),
    }
  }

  /// What [`Self::shown`] made.
  fn read(text: &str) -> Option<Self> {
    let (kind, rest) = text.split_once(": ")?;
    let (_, rest) = rest.split_once(' ')?;
    match kind {
      "Address" => parse_ip(rest).map(Self::Address),
      "Range" => {
        let (from, to) = rest.split_once('-')?;
        Some(Self::Range(parse_ip(from)?, parse_ip(to)?))
      },
      "Subnet" => subnet(rest),
      _ => None,
    }
  }
}

fn subnet(text: &str) -> Option<Rule> {
  let (network, prefix) = text.split_once('/')?;
  let (network, prefix) = (parse_ip(network)?, prefix.parse().ok()?);
  (prefix <= if network.is_ipv4() { 32 } else { 128 }).then_some(Rule::Subnet(network, prefix))
}

/// The rules of a [`BlockList`], which a server or a socket goes on asking.
#[derive(Clone, Default)]
pub(super) struct Rules(Rc<RefCell<Vec<Rule>>>);

impl Rules {
  pub fn has(&self, ip: IpAddr) -> bool {
    // An IPv4 address written as an IPv6 one is the same address.
    let mapped = match ip {
      IpAddr::V6(ip) => ip.to_ipv4_mapped().map(IpAddr::V4),
      IpAddr::V4(_) => None,
    };
    let rules = self.0.borrow();
    rules
      .iter()
      .any(|rule| rule.has(ip) || mapped.is_some_and(|ip| rule.has(ip)))
  }

  /// Those of a script's `BlockList`.
  pub fn of(ctx: &Ctx<'_>, value: &Value<'_>) -> Result<Option<Self>> {
    if !check::truthy(value)? {
      return Ok(None);
    }
    match Class::<BlockList>::from_value(value) {
      Ok(list) => Ok(Some(list.borrow().rules.clone())),
      Err(_) => Err(check::invalid_type(
        ctx,
        "options.blockList",
        "an instance of net.BlockList",
        value,
      )),
    }
  }
}

#[rquickjs::class]
#[derive(Trace, JsLifetime, Default)]
pub struct BlockList {
  #[qjs(skip_trace)]
  rules: Rules,
}

/// An address given as itself or as text with its family.
fn read(ctx: &Ctx<'_>, address: &Value<'_>, family: Option<&Value<'_>>, name: &str) -> Result<IpAddr> {
  if let Ok(address) = Class::<SocketAddress>::from_value(address) {
    return Ok(address.borrow().ip);
  }
  check::string(ctx, address, name)?;
  let v4 = match family {
    Some(family) if !family.is_undefined() => {
      check::string(ctx, family, "family")?;
      is_v4(ctx, family, "options.family")?
    },
    _ => true,
  };
  parse_ip(&text_of(address)?)
    .filter(|ip| ip.is_ipv4() == v4)
    .ok_or_else(|| invalid(ctx))
}

fn prefix(ctx: &Ctx<'_>, network: IpAddr, value: &Value<'_>) -> Result<u8> {
  let most = if network.is_ipv4() { 32.0 } else { 128.0 };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // At most 128, and whole.
  check::between(ctx, value, "prefix", 0.0, most).map(|prefix| prefix as u8)
}

fn cidr(ctx: &Ctx<'_>, value: &Value<'_>, name: &str) -> Result<Rule> {
  check::string(ctx, value, name)?;
  subnet(&text_of(value)?)
    .ok_or_else(|| check::invalid_value(ctx, "TypeError", name, value, "must be a valid CIDR range"))
}

impl BlockList {
  /// The newest is the first shown.
  fn add(&self, rule: Rule) {
    let mut rules = self.rules.0.borrow_mut();
    if !rules.contains(&rule) {
      rules.insert(0, rule);
    }
  }

  fn remove(&self, rule: Rule) {
    self.rules.0.borrow_mut().retain(|known| *known != rule);
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl BlockList {
  #[qjs(constructor)]
  pub fn new() -> Self {
    Self::default()
  }

  pub fn add_address<'js>(&self, ctx: Ctx<'js>, address: Value<'js>, family: Opt<Value<'js>>) -> Result<()> {
    self.add(Rule::Address(read(&ctx, &address, family.0.as_ref(), "address")?));
    Ok(())
  }

  pub fn add_addresses<'js>(&self, ctx: Ctx<'js>, addresses: Value<'js>, family: Opt<Value<'js>>) -> Result<()> {
    let Some(list) = addresses.as_array() else {
      return Err(check::invalid_type(
        &ctx,
        "addresses",
        "an instance of Array",
        &addresses,
      ));
    };
    let mut read_all = Vec::with_capacity(list.len());
    for (at, address) in list.iter::<Value<'js>>().enumerate() {
      let name = format!("addresses[{at}]");
      read_all.push(read(&ctx, &address?, family.0.as_ref(), &name)?);
    }
    for ip in read_all {
      self.add(Rule::Address(ip));
    }
    Ok(())
  }

  pub fn remove_address<'js>(&self, ctx: Ctx<'js>, address: Value<'js>, family: Opt<Value<'js>>) -> Result<()> {
    self.remove(Rule::Address(read(&ctx, &address, family.0.as_ref(), "address")?));
    Ok(())
  }

  pub fn add_range<'js>(
    &self,
    ctx: Ctx<'js>,
    start: Value<'js>,
    end: Value<'js>,
    family: Opt<Value<'js>>,
  ) -> Result<()> {
    let from = read(&ctx, &start, family.0.as_ref(), "start")?;
    let to = read(&ctx, &end, family.0.as_ref(), "end")?;
    if from.is_ipv4() != to.is_ipv4() || bits(from) > bits(to) {
      return Err(check::invalid_value(
        &ctx,
        "TypeError",
        "start",
        &start,
        "must come before end",
      ));
    }
    self.add(Rule::Range(from, to));
    Ok(())
  }

  pub fn remove_range<'js>(
    &self,
    ctx: Ctx<'js>,
    start: Value<'js>,
    end: Value<'js>,
    family: Opt<Value<'js>>,
  ) -> Result<()> {
    let from = read(&ctx, &start, family.0.as_ref(), "start")?;
    self.remove(Rule::Range(from, read(&ctx, &end, family.0.as_ref(), "end")?));
    Ok(())
  }

  pub fn add_subnet<'js>(
    &self,
    ctx: Ctx<'js>,
    network: Value<'js>,
    size: Value<'js>,
    family: Opt<Value<'js>>,
  ) -> Result<()> {
    let network = read(&ctx, &network, family.0.as_ref(), "network")?;
    self.add(Rule::Subnet(network, prefix(&ctx, network, &size)?));
    Ok(())
  }

  pub fn remove_subnet<'js>(
    &self,
    ctx: Ctx<'js>,
    network: Value<'js>,
    size: Value<'js>,
    family: Opt<Value<'js>>,
  ) -> Result<()> {
    let network = read(&ctx, &network, family.0.as_ref(), "network")?;
    self.remove(Rule::Subnet(network, prefix(&ctx, network, &size)?));
    Ok(())
  }

  #[qjs(rename = "addCIDR")]
  pub fn add_cidr(&self, ctx: Ctx<'_>, range: Value<'_>) -> Result<()> {
    self.add(cidr(&ctx, &range, "cidr")?);
    Ok(())
  }

  #[qjs(rename = "addCIDRs")]
  pub fn add_cidrs<'js>(&self, ctx: Ctx<'js>, ranges: Value<'js>) -> Result<()> {
    let Some(list) = ranges.as_array() else {
      return Err(check::invalid_type(&ctx, "cidrs", "an instance of Array", &ranges));
    };
    let mut rules = Vec::with_capacity(list.len());
    for (at, range) in list.iter::<Value<'js>>().enumerate() {
      rules.push(cidr(&ctx, &range?, &format!("cidrs[{at}]"))?);
    }
    for rule in rules {
      self.add(rule);
    }
    Ok(())
  }

  #[qjs(rename = "removeCIDR")]
  pub fn remove_cidr(&self, ctx: Ctx<'_>, range: Value<'_>) -> Result<()> {
    self.remove(cidr(&ctx, &range, "cidr")?);
    Ok(())
  }

  pub fn check<'js>(&self, ctx: Ctx<'js>, address: Value<'js>, family: Opt<Value<'js>>) -> Result<bool> {
    if Class::<SocketAddress>::from_value(&address).is_err() {
      check::string(&ctx, &address, "address")?;
      if let Some(family) = family.0.as_ref().filter(|family| !family.is_undefined()) {
        check::string(&ctx, family, "family")?;
      }
    }
    if let Ok(ip) = read(&ctx, &address, family.0.as_ref(), "address") {
      return Ok(self.rules.has(ip));
    }
    // What is no address is on no list.
    ctx.catch();
    Ok(false)
  }

  pub fn clear(&self) {
    self.rules.0.borrow_mut().clear();
  }

  #[qjs(get, configurable)]
  pub fn rules(&self) -> Vec<String> {
    let rules = self.rules.0.borrow();
    // Addresses come first, those of IPv4 before the others.
    let place = |rule: &&Rule| match rule {
      Rule::Address(ip) if ip.is_ipv4() => 0,
      Rule::Address(_) => 1,
      _ => 2,
    };
    let mut shown: Vec<&Rule> = rules.iter().collect();
    shown.sort_by_key(place);
    shown.into_iter().map(|rule| rule.shown()).collect()
  }

  #[qjs(get, configurable)]
  pub fn size(&self) -> usize {
    self.rules.0.borrow().len()
  }

  #[qjs(rename = "toJSON")]
  pub fn to_json(&self) -> Vec<String> {
    self.rules()
  }

  #[qjs(rename = "fromJSON")]
  pub fn read_json<'js>(&self, ctx: Ctx<'js>, data: Value<'js>) -> Result<()> {
    let wrong = |data: &Value<'js>| {
      let expected = "of type string or an instance of string[]";
      check::invalid_type(&ctx, "data", expected, data)
    };
    let list = if data.is_string() {
      crate::json::parse(&ctx, text_of(&data)?.as_bytes())?
    } else {
      data
    };
    let Some(items) = list.as_array() else {
      return Err(wrong(&list));
    };
    let mut rules = Vec::with_capacity(items.len());
    for item in items.iter::<Value<'js>>() {
      let item = item?;
      if !item.is_string() {
        return Err(wrong(&list));
      }
      rules.extend(Rule::read(&text_of(&item)?));
    }
    for rule in rules {
      self.add(rule);
    }
    Ok(())
  }

  #[qjs(static)]
  pub fn is_block_list(value: Value<'_>) -> bool {
    Class::<Self>::from_value(&value).is_ok()
  }
}

/// What a [`BlockList`] names `PRIVATE_RANGES`.
const PRIVATE: &[&str] = &[
  "10.0.0.0/8",
  "172.16.0.0/12",
  "192.168.0.0/16",
  "0.0.0.0/8",
  "127.0.0.0/8",
  "::1/128",
  "::/128",
  "169.254.0.0/16",
  "fe80::/10",
  "fc00::/7",
  "100.64.0.0/10",
  "198.18.0.0/15",
];

pub(super) fn install<'js>(ctx: &Ctx<'js>, net: &Object<'js>) -> Result<()> {
  Class::<SocketAddress>::define(net)?;
  Class::<BlockList>::define(net)?;
  let ranges = Array::new(ctx.clone())?;
  for (at, range) in PRIVATE.iter().enumerate() {
    ranges.set(at, *range)?;
  }
  let freeze: rquickjs::Function<'js> = ctx.globals().read::<Object<'js>>("Object")?.read("freeze")?;
  let ranges: Value<'js> = freeze.call((ranges,))?;
  net.read::<Object<'js>>("BlockList")?.write("PRIVATE_RANGES", ranges)
}
