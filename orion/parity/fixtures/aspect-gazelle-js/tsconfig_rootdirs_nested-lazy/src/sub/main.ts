// src/sub/ maps to gen/sub/: tsc applies the import to the importing file's
// place in its rootDir.
import { y } from './y.js';
import { y as yTs } from './y.ts';
import { z } from './deep/z.js';
import { x } from '../x.js';
export const main = [y, yTs, z, x];
