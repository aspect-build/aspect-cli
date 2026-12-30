// './lib/x.js' names both x.js and the file x.ts emits, so it stays ambiguous.
import { x } from './lib/x.js';
export const main = x;
