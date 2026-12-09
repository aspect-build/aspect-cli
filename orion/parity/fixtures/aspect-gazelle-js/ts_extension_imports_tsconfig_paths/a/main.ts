// tsconfig 'paths' that map to sources spelled with their .ts extension,
// and to the .js files sources emit.
import { lib } from '@b/lib.ts';
import { exact } from '@exact';
import { other } from '@exactjs';
import { js } from '@e/js.js';
export const main = [lib, exact, other, js];
