const { StringDecoder } = require('string_decoder');
return ['3d|d8','3d|d8|4d|dc','3d|d84d','3d|d84ddc','61003d|d8','61003d|d84ddc','3dd8|61','3dd8|6100','3dd8|3dd8|4ddc','3dd8|3d|d8|4ddc','3d|d83dd8','61|003d|d8','3d|d8|61|00','d8|d8|d8|d8|d8'].map((pieces) => {
  const decoder = new StringDecoder('utf16le');
  const texts = pieces.split('|').map((piece) => [escape(decoder.write(Buffer.from(piece, 'hex'))), decoder.lastNeed, decoder.lastTotal]);
  return [...texts, escape(decoder.end())];
})
