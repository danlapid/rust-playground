import './subarray.js';
import { WorkerEntrypoint } from 'cloudflare:workers';
import fs from 'node:fs';
import DefaultEntrypoint from '../build/index.js';
import createRustc from './generated/rustc.mjs';
import rustcWasm from './generated/rustc.wasm';

const EIO = 29;
const ENODEV = 43;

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

const host = {
  createRustc,
  rustcWasm,
  readFileSync: (path) => fs.readFileSync(path),
  mountRemote,
};

export class Compiler extends WorkerEntrypoint {
  rustc(request) {
    return DefaultEntrypoint.prototype.compiler_rustc(request, this.env, host);
  }

  procMacroCount(module) {
    return DefaultEntrypoint.prototype.compiler_proc_macro_count(module, this.env);
  }

  compile(request) {
    return DefaultEntrypoint.prototype.compiler_compile(request, this.env, host);
  }
}

export default DefaultEntrypoint;
