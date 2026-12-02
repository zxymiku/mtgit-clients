import { readFile } from 'node:fs/promises';
import { build } from 'esbuild';

const threeLicense = await readFile(new URL('./node_modules/three/LICENSE', import.meta.url), 'utf8');
await build({
  entryPoints: ['cad-preview.js'],
  bundle: true,
  minify: true,
  format: 'esm',
  banner: { js: `/*!\n${threeLicense.trim()}\n*/` },
  outfile: 'dist/cad-preview.js',
});
