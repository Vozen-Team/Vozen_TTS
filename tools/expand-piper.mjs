// Run against a local models directory. Keep restricted/unreviewed models in QA only.
import { mkdir, readdir, readFile, writeFile, link, unlink, mkdtemp, rmdir } from 'node:fs/promises';
import { join } from 'node:path';
import { createHash } from 'node:crypto';

const revision = '58a8b9408e89ae616f72cdef2df05ebce43aa58d';
const base = 'https://huggingface.co/rhasspy/piper-voices/resolve/' + revision + '/';
const models = [
  'af_ZA-google', 'bg_BG-dimitar', 'bn_BD-google', 'et_EE-news', 'eu_ES-antton',
  'gu_IN-google', 'kn_IN-google', 'lt_LT-reginute1', 'ml_IN-google', 'mr_IN-google',
  'no_NO-talesyntese', 'si_LK-google', 'sq_AL-edon', 'ta_IN-google',
  'te_IN-venkatesh', 'ur_PK-aegis_female',
];
const review = ['he_IL-saspeech', 'hi_IN-rohan', 'id_ID-news_tts',
  'ja_JP-hi_fi_captain', 'ko_KR-kss', 'th_TH-tsync2'];
const qa = process.argv[2] === '--review-only';
if (process.argv.length > 2 && !qa) throw Error('Expected no arguments or --review-only');
const dir = qa ? 'target/piper-review/models' : 'models';
await mkdir(dir, {recursive:true});
const installed = new Set((await readdir(dir)).filter(f => f.endsWith('.onnx')).map(f => f.split('_')[0]));

async function fetchFile(path) {
  const res = await fetch(base + path, {signal: AbortSignal.timeout(120000)});
  if (!res.ok) throw Error(path + ': HTTP ' + res.status);
  return Buffer.from(await res.arrayBuffer());
}
const catalog = JSON.parse(await fetchFile('voices.json'));
async function add(stem) {
  if (installed.has(stem.split('_')[0])) return console.log('Kept:', stem.split('_')[0]);
  const key = stem + '-medium';
  // "-google-" is reserved for synthetic Google-only entries in Vozen.
  const local = key.replace('-google-', '-piper_google-');
  const files = catalog[key].files;
  const temp = await mkdtemp(join(dir, '.voice-'));
  try {
    for (const suffix of ['MODEL_CARD', '.onnx.json', '.onnx']) {
      const path = Object.keys(files).find(p => p.endsWith('/' + (suffix === 'MODEL_CARD' ? suffix : key + suffix)));
      if (!path) throw Error(key + ': missing ' + suffix);
      const data = await fetchFile(path);
      if (data.length !== files[path].size_bytes ||
          createHash('md5').update(data).digest('hex') !== files[path].md5_digest)
        throw Error(path + ': checksum mismatch');
      const name = local + (suffix === 'MODEL_CARD' ? '.MODEL_CARD' : suffix);
      await writeFile(join(temp, name), data);
    }
    // Publish the ONNX last. Never overwrite local files, even on a retry.
    for (const suffix of ['.MODEL_CARD', '.onnx.json', '.onnx']) {
      const name = local + suffix;
      try { await link(join(temp, name), join(dir, name)); }
      catch (err) {
        if (err.code !== 'EEXIST' || !(await readFile(join(temp,name))).equals(await readFile(join(dir,name)))) throw err;
      }
    }
    console.log('Added:', local);
  } finally {
    for (const file of await readdir(temp)) await unlink(join(temp,file));
    await rmdir(temp);
  }
}
const queue = [...(qa ? review : models)];
async function worker() {
  while (queue.length) {
    const stem = queue.shift();
    try { await add(stem); }
    catch (err) { console.error(stem, err.message); process.exitCode = 1; }
  }
}
await Promise.all([worker(), worker()]);
