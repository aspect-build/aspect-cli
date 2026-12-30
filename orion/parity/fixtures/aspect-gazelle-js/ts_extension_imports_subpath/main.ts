// Subpath imports that package.json 'imports' maps to a source spelled with
// its .ts extension, and to the .js file a source emits.
import { x } from '#lib/x';
import { y } from '#emitted/y';
export const main = [x, y];
