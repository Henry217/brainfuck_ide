// Copy the shared IDE page into dist-web, using bundled fonts and the Tauri bridge.
import { cpSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = dirname(fileURLToPath(import.meta.url));
const out = join(root, 'dist-web');

rmSync(out, { recursive: true, force: true });
cpSync(join(root, 'web'), out, { recursive: true });

const fontLink = /<link href="https:\/\/fonts\.googleapis\.com[^"]*" rel="stylesheet">/;
let html = readFileSync(join(root, '../bfide/index.html'), 'utf8');
if (!fontLink.test(html)) throw new Error('Google Fonts link not found in index.html; cannot insert bridge.js');
html = html
  .replace(/<link rel="preconnect"[^>]*>\r?\n/g, '')
  .replace(fontLink, '<link href="fonts.css" rel="stylesheet">\n<script src="bridge.js"></script>');
writeFileSync(join(out, 'index.html'), html);
