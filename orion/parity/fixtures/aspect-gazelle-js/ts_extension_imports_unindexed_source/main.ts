// x.ts is in no rule: the js_library that provides x.js, the file x.ts emits, wins over the raw file.
import { x } from './lib/x.ts';
// Nothing provides y.js, so the raw file y.ts is the resolution.
import { y } from './lib/y.ts';
export const main = [x, y];
