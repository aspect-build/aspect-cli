// gen/ is merged with src/ by tsconfig rootDirs.
import { x } from './x.js';
import { x as xTs } from './x.ts';
export const main = [x, xTs];
