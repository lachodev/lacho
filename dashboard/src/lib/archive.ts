const SKIP = new Set(["node_modules", ".git", "target", ".DS_Store"]);

/** Pack a picked folder as `.tar.gz`. Skips dependency and build directories. */
export async function folderTarGz(files: File[]): Promise<Blob> {
  const parts: Uint8Array[] = [];
  let kept = 0;
  for (const file of files) {
    const raw = (file.webkitRelativePath || file.name).replaceAll("\\", "/").replace(/^\.?\//, "");
    const slash = raw.indexOf("/");
    const path = slash === -1 ? raw : raw.slice(slash + 1);
    if (!path || path.split("/").some((part) => SKIP.has(part))) continue;
    const data = new Uint8Array(await file.arrayBuffer());
    parts.push(tarHeader(path, data.length));
    parts.push(data);
    const pad = (512 - (data.length % 512)) % 512;
    if (pad) parts.push(new Uint8Array(pad));
    kept += 1;
  }
  if (!kept) throw new Error("That folder has no files to upload");
  parts.push(new Uint8Array(1024));
  if (typeof CompressionStream === "undefined") throw new Error("This browser cannot gzip the folder");
  const gz = new Blob(parts.map((part) => part.buffer.slice(part.byteOffset, part.byteOffset + part.byteLength) as ArrayBuffer)).stream().pipeThrough(new CompressionStream("gzip"));
  return new Response(gz).blob();
}

function tarHeader(path: string, size: number): Uint8Array {
  const buf = new Uint8Array(512);
  const slash = path.lastIndexOf("/");
  let name = path;
  let prefix = "";
  if (path.length > 100) {
    if (slash <= 0 || slash > 155 || path.length - slash - 1 > 100) {
      throw new Error(`Path is too long for a tar archive: ${path}`);
    }
    prefix = path.slice(0, slash);
    name = path.slice(slash + 1);
  }
  write(buf, 0, name);
  write(buf, 100, octal(0o644, 8));
  write(buf, 108, octal(0, 8));
  write(buf, 116, octal(0, 8));
  write(buf, 124, octal(size, 12));
  write(buf, 136, octal(Math.floor(Date.now() / 1000), 12));
  buf.fill(0x20, 148, 156);
  buf[156] = 0x30;
  write(buf, 257, "ustar\0");
  write(buf, 263, "00");
  write(buf, 345, prefix);
  let sum = 0;
  for (const byte of buf) sum += byte;
  write(buf, 148, sum.toString(8).padStart(6, "0") + "\0 ");
  return buf;
}

function octal(value: number, length: number): string {
  return value.toString(8).padStart(length - 1, "0") + "\0";
}

function write(buf: Uint8Array, offset: number, text: string) {
  const bytes = new TextEncoder().encode(text);
  buf.set(bytes.subarray(0, buf.length - offset), offset);
}
