// Node helper for toolchain/try-rustc.mjs: reads std's compressed metadata pages
// (workers/compiler/assets/sysroot/*.z) and mounts the sysroot into rustc's Emscripten FS.
import zlib from 'node:zlib';

const PAGE = 16 * 1024;
const EIO = 29;
const ENODEV = 43;
const scratch = Buffer.alloc(PAGE);

function readPages(size, page, position, length) {
  const end = Math.min(position + length, size);
  const first = Math.floor(position / PAGE);
  if (end <= (first + 1) * PAGE) {
    const buf = zlib.inflateRawSync(page(first));
    buf.copy(scratch);
    return new Uint8Array(scratch.buffer, scratch.byteOffset + (position - first * PAGE), end - position);
  }
  const out = new Uint8Array(Math.max(0, end - position));
  for (let p = first; p * PAGE < end; p++) {
    const buf = zlib.inflateRawSync(page(p));
    const from = Math.max(position, p * PAGE);
    const to = Math.min(end, (p + 1) * PAGE);
    out.set(buf.subarray(from - p * PAGE, to - p * PAGE), from - position);
  }
  return out;
}

function mountRemote(FS, path, size, read) {
  FS.mkdirTree(path.slice(0, path.lastIndexOf('/')) || '/');
  FS.writeFile(path, new Uint8Array(0));
  const node = FS.lookupPath(path).node;
  node.usedBytes = size;
  node.remote = { read, pending: null };
  node.stream_ops = {
    ...node.stream_ops,
    read(stream, buffer, offset, length, position) {
      const fetched = stream.node.remote.pending;
      const start = position - (fetched?.position ?? 0);
      if (!fetched || start < 0 || start + length > fetched.bytes.length) throw new FS.ErrnoError(EIO);
      buffer.set(fetched.bytes.subarray(start, start + length), offset);
      return length;
    },
    mmap() {
      throw new FS.ErrnoError(ENODEV);
    },
  };
}

export function pagesFromFiles(manifest, file) {
  return async (wanted) =>
    Object.fromEntries(
      await Promise.all(
        Object.entries(wanted).map(async ([name, pages]) => {
          const data = await file(name);
          const offsets = manifest.offsets[name];
          return [name, pages.map((p) => data.subarray(offsets[p], offsets[p + 1]))];
        }),
      ),
    );
}

export function cachedPages(manifest, fetch) {
  const cache = new Map();
  const key = (name, page) => `${name}:${page}`;
  const fetchMissing = async (wanted) => {
    const missing = Object.fromEntries(
      Object.entries(wanted)
        .map(([name, pages]) => [name, pages.filter((p) => !cache.has(key(name, p)))])
        .filter(([, pages]) => pages.length),
    );
    if (!Object.keys(missing).length) return;
    const fetched = await fetch(missing);
    for (const [name, pages] of Object.entries(missing)) pages.forEach((p, i) => cache.set(key(name, p), fetched[name][i]));
  };
  const pagesOf = (name) => Array.from({ length: Math.ceil(manifest.rmeta[name] / PAGE) }, (_, p) => p);
  let fetched;
  const prefetch = () =>
    (fetched ??= fetchMissing(Object.fromEntries(Object.keys(manifest.rmeta).map((name) => [name, pagesOf(name)]))).catch((e) => {
      fetched = undefined;
      throw e;
    }));
  const read = async (name, position, length) => {
    const size = manifest.rmeta[name];
    const wanted = pagesOf(name).filter((p) => p * PAGE < Math.min(position + length, size) && (p + 1) * PAGE > position);
    await fetchMissing({ [name]: wanted });
    return readPages(size, (p) => cache.get(key(name, p)), position, length);
  };
  return { prefetch, read };
}

export function mountSysroot(FS, root, manifest, rlib, read) {
  const dir = `${root}/${manifest.dir}`;
  FS.mkdirTree(dir);
  for (const name of manifest.rlibs) FS.writeFile(`${dir}/${name}`, rlib(name), { canOwn: true });
  for (const [name, size] of Object.entries(manifest.rmeta)) {
    mountRemote(FS, `${dir}/${name}`, size, (position, length) => read(name, position, length));
  }
}
