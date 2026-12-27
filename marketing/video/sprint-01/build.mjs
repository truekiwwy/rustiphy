// Usage, from marketing/video: node sprint-01/build.mjs [captions]
// Writes the .srt and .vtt files, then renders both films and thumbnails to sprint-01/out/.
import {execFile} from 'node:child_process';
import {readFileSync, writeFileSync} from 'node:fs';
import path from 'node:path';
import {promisify} from 'node:util';

const here = import.meta.dirname;
const films = {CrossRepo: 'cross-repo', Bounded: 'bounded'};
const stamp = (s, dot) => new Date(Math.round(s * 1000)).toISOString().slice(11, 23).replace('.', dot);

for (const name of Object.values(films)) {
  const cues = JSON.parse(readFileSync(path.join(here, `${name}.cues.json`), 'utf8'));
  const block = (dot) => cues.map((c, i) => `${i + 1}\n${stamp(c.from, dot)} --> ${stamp(c.to, dot)}\n${c.text}\n`).join('\n');
  writeFileSync(path.join(here, `${name}.srt`), block(','));
  writeFileSync(path.join(here, `${name}.vtt`), `WEBVTT\n\n${block('.')}`);
}
if (process.argv[2] === 'captions') process.exit();

const run = promisify(execFile);
const cli = path.join(here, '../node_modules/@remotion/cli/remotion-cli.js');
const remotion = (...args) => run(process.execPath, [cli, ...args], {cwd: path.join(here, '..'), maxBuffer: 1 << 26});
const entry = 'sprint-01/src/index.tsx';
await Promise.all(Object.entries(films).map(async ([id, name]) => {
  await remotion('still', entry, `${id}Thumb`, `sprint-01/out/${name}-thumb.png`);
  await remotion('render', entry, id, `sprint-01/out/${name}.mp4`, '--concurrency=4', '--muted');
  console.log(`sprint-01/out/${name}.mp4`);
}));
