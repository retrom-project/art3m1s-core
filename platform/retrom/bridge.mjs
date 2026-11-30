// Retrom Artemis Bridge Entry (MPL-2.0).
// Exposes globalThis.retromArtemis implementing the artemis-host-v1 FileSaveCore ABI.

import createArtemisWasm from "./build/artemis-retrom-wasm.js";
import {createArtemisSession} from "./host.mjs";

export const abi = "artemis-host-v1";

export async function create(options) {
  return createArtemisSession(createArtemisWasm, options);
}

globalThis.retromArtemis = Object.freeze({abi, create});
