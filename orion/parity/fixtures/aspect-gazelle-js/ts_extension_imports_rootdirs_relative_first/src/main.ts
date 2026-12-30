// The relative path, src/lib, provides x.js and x.d.ts and wins over gen/lib/x.ts in the other root.
import { a } from './lib/x.ts';

console.log(a);
