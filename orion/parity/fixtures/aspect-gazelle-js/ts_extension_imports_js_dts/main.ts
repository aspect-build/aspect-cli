// x.ts and y.mts don't exist: tsc finds x.d.ts and y.d.mts, and emits './lib/x.js' and './lib/y.mjs'.
import { x } from './lib/x.ts';
import { y } from './lib/y.mts';
export const main = [x, y];
