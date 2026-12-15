import { WorkerEntrypoint } from 'cloudflare:workers';
import DefaultEntrypoint from '../build/index.js';
import createLld from './generated/lld.mjs';
import lldWasm from './generated/lld.wasm';

export class Linker extends WorkerEntrypoint {
  link(request) {
    return DefaultEntrypoint.prototype.linker_link(request, createLld, lldWasm);
  }
}

export default DefaultEntrypoint;
