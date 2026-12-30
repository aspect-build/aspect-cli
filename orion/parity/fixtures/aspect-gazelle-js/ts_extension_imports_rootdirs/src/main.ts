// './a.ts' and './b.js' are in gen/, merged with src/ by tsconfig rootDirs.
import { a } from './a.ts';
import { b } from './b.js';
export const main = [a, b];
