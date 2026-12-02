import { createHash, createPrivateKey, createPublicKey, sign, verify } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../..');

const [
  exeArg = 'windows/src-tauri/target/release/mtgit-windows-client.exe',
  outDirArg = 'release-artifacts',
  confArg = 'windows/src-tauri/tauri.conf.json',
  pubKeyArg = 'windows/src-tauri/src/ota_public_key.hex',
] = process.argv.slice(2);

const resolvePath = (p) => (path.isAbsolute(p) ? p : path.resolve(repoRoot, p));

const executablePath = resolvePath(exeArg);
const outputDir = resolvePath(outDirArg);
const confPath = resolvePath(confArg);
const pubKeyPath = resolvePath(pubKeyArg);

const privKeyB64 = (process.env.WINDOWS_OTA_PRIVATE_KEY_BASE64 || '').trim();
if (!privKeyB64) {
  throw new Error('Missing WINDOWS_OTA_PRIVATE_KEY_BASE64 environment variable.');
}

const config = JSON.parse(fs.readFileSync(confPath, 'utf8'));
const version = String(config.version || '').trim();
if (!/^\d+\.\d+\.\d+$/.test(version)) {
  throw new Error(`Invalid Windows version in tauri.conf.json: ${version}`);
}

const exe = fs.readFileSync(executablePath);
if (
  exe.length < 4096 ||
  exe.length > 128 * 1024 * 1024 ||
  exe.subarray(0, 2).toString('latin1') !== 'MZ'
) {
  throw new Error(`Invalid Windows executable: ${executablePath} (${exe.length} bytes)`);
}

const gz = gzipSync(exe, { level: 9 });
if (gz.length < 1 || gz.length > 32 * 1024 * 1024) {
  throw new Error(`Unexpected gzipped OTA size: ${gz.length} bytes`);
}

const sha256Hex = (bytes) => createHash('sha256').update(bytes).digest('hex');
const metadata = {
  version,
  signatureVersion: 2,
  gzSize: gz.length,
  gzSha256: sha256Hex(gz),
  exeSize: exe.length,
  exeSha256: sha256Hex(exe),
  publishedAt: new Date().toISOString(),
};

const payload = `MTGit Windows OTA v2\n${metadata.version}\n${metadata.gzSize}\n${metadata.gzSha256}\n${metadata.exeSize}\n${metadata.exeSha256}\n`;

const privatePem = Buffer.from(privKeyB64, 'base64').toString('utf8');
const privateKey = createPrivateKey(privatePem);
const signature = sign(null, Buffer.from(payload, 'utf8'), privateKey);

const publicHex = fs.readFileSync(pubKeyPath, 'utf8').trim();
if (!/^[a-f0-9]{64}$/i.test(publicHex)) {
  throw new Error(`Invalid Ed25519 public key hex in ${pubKeyPath}`);
}
const publicKey = createPublicKey({
  key: Buffer.from(`302a300506032b6570032100${publicHex}`, 'hex'),
  format: 'der',
  type: 'spki',
});

if (!verify(null, Buffer.from(payload, 'utf8'), publicKey, signature)) {
  throw new Error('Generated Ed25519 signature does not match windows/src-tauri/src/ota_public_key.hex');
}

const baseName = `mtgit-windows-x64-ota-v${version}`;
fs.mkdirSync(outputDir, { recursive: true });
fs.writeFileSync(path.join(outputDir, `${baseName}.exe.gz`), gz);
fs.writeFileSync(
  path.join(outputDir, `${baseName}.json`),
  `${JSON.stringify({ ...metadata, signature: signature.toString('hex') }, null, 2)}\n`,
  'utf8',
);

console.log(
  `Prepared signed Windows OTA v${version}: gz=${gz.length} bytes, exe=${exe.length} bytes`,
);
