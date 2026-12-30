// ../outside is outside the workspace, so './z.js' names no file in it,
// not outside/sub/z.ts.
import { z } from './z.js';
export const main = z;
