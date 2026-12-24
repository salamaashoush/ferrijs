export default function streamConsumers({ Blob, Buffer, TextDecoder }) {
  async function blob(stream) {
    const chunks = [];
    for await (const chunk of stream) chunks.push(chunk);
    return new Blob(chunks);
  }

  const arrayBuffer = async (stream) => (await blob(stream)).arrayBuffer();
  const bytes = async (stream) => new Uint8Array(await arrayBuffer(stream));
  const buffer = async (stream) => Buffer.from(await arrayBuffer(stream));

  async function text(stream) {
    const decoder = new TextDecoder();
    let out = "";
    for await (const chunk of stream) out += typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true });
    return out + decoder.decode();
  }

  const json = async (stream) => JSON.parse(await text(stream));

  return { arrayBuffer, blob, buffer, bytes, json, text };
}
