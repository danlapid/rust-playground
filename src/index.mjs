import { WorkerEntrypoint, exports as workerExports } from 'cloudflare:workers';
import DefaultEntrypoint from '../build/index.js';

DefaultEntrypoint.prototype.init_exports(workerExports);

DefaultEntrypoint.prototype.runProgram = function (wasm, options) {
  return DefaultEntrypoint.prototype.playground_run_program(this.env, wasm, options);
};

export class Cached extends WorkerEntrypoint {
  fetch(request) {
    return DefaultEntrypoint.prototype.cached_fetch(request, this.env);
  }
}

export default DefaultEntrypoint;
