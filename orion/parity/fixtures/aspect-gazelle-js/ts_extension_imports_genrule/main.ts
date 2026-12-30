// gen.ts doesn't exist: tsc finds the generated gen.d.ts, and emits './lib/gen.js'.
import { gen } from './lib/gen.ts';
export const main = gen;
