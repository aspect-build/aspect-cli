// './lib/x.ts' names x.ts alone, though x.js, another target's source, is where x.ts emits.
import { x } from './lib/x.ts';
// The emitted spelling of a source resolves as it always has.
import { util } from './lib/util.js';
export const main = [x, util];
