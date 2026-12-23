import { readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';

const root = resolve(import.meta.dirname, '..');

function readJson(relativePath) {
  const path = resolve(root, relativePath);
  try {
    return JSON.parse(readFileSync(path, 'utf8'));
  } catch (error) {
    throw new Error(`invalid contract ${relativePath}: ${error.message}`);
  }
}

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

function assertUnique(values, label) {
  const unique = new Set(values);
  assert(unique.size === values.length, `${label} contains duplicates`);
}

function commandNames(commands, path = []) {
  return commands.flatMap((command) => {
    const commandPath = [...path, command.name];
    return [commandPath.join(' '), ...commandNames(command.options ?? [], commandPath)];
  });
}

const commands = readJson('contracts/discord-commands.json');
assert(commands.schema_version === 1, 'Discord command contract schema must be version 1');
assert(
  commands.public_commands?.length === 40,
  'Discord command contract must contain 40 public commands',
);
assert(
  commands.owner_commands?.length === 2,
  'Discord command contract must contain 2 owner commands',
);
assertUnique(
  commandNames([...commands.public_commands, ...commands.owner_commands]),
  'Discord command paths',
);

// The public documents tell people which command to run, so every command they name must exist.
function commandExists([name, ...rest], options = commands.public_commands) {
  const subcommands = options.filter((option) => option.type === 1 || option.type === 2);
  // After a command without subcommands come its arguments, as in `/voice detection on`.
  if (name === undefined || subcommands.length === 0) return true;
  const command = subcommands.find((option) => option.name === name);
  return command !== undefined && commandExists(rest, command.options ?? []);
}
for (const document of ['PRIVACY.md', 'TERMS.md', 'README.md']) {
  const text = readFileSync(resolve(root, document), 'utf8');
  for (const [, code] of text.matchAll(/`([^`\r\n]+)`/g)) {
    if (!code.startsWith('/') || /^\/(?:api|tmp)\b/.test(code)) continue;
    assert(
      commandExists(code.slice(1).split(' ')),
      `${document} names a command that does not exist: ${code}`,
    );
  }
  // An exact count goes stale with every new voice: write a rounded one, such as `50+ voices`.
  assert(
    !/\d (?:\w+ )?(?:voices|languages)\b/.test(text),
    `${document} gives an exact number of voices or languages`,
  );
}

const schema = readJson('contracts/sqlite-schema.json');
assert(schema.schema_version === 1, 'SQLite contract schema must be version 1');
assert(schema.objects?.length > 0, 'SQLite contract must contain objects');
assertUnique(
  schema.objects.map((object) => object.name),
  'SQLite schema objects',
);
assert(
  schema.objects.every(
    (object) => ['table', 'index'].includes(object.type) && /^CREATE /.test(object.sql),
  ),
  'SQLite contract contains an invalid object',
);

const voiceI18n = readJson('contracts/voice-response-i18n.json');
assert(voiceI18n.schema_version === 1, 'voice response contract schema must be version 1');
assert(voiceI18n.default_locale === 'en', 'voice response contract must default to English');
assertUnique(voiceI18n.supported_locales, 'voice response locales');
assertUnique(voiceI18n.keys, 'voice response keys');
// A key the catalogue lacks renders nothing, without an error, so every key written literally in
// the bot must exist: those given to the localizer and those in a namespace of the catalogue.
const notCatalogueKeys = new Set(['tts.db', 'voice.wav', 'vote.create']);
const voiceNamespaces = new Set(voiceI18n.keys.map((key) => key.split('.')[0]));
const rustSources = readdirSync(resolve(root, 'crates'), { recursive: true, encoding: 'utf8' });
for (const path of rustSources.filter((file) => file.endsWith('.rs'))) {
  const source = readFileSync(resolve(root, 'crates', path), 'utf8');
  const rendered = [...source.matchAll(/\.(?:render_key|render|message)\(\s*"([^"]+)"/g)];
  const named = [...source.matchAll(/"(([a-zA-Z]+)(?:\.[a-zA-Z0-9-]+)+)"/g)].filter(
    ([, key, namespace]) => voiceNamespaces.has(namespace) && !notCatalogueKeys.has(key),
  );
  for (const [, key] of [...rendered, ...named]) {
    assert(
      voiceI18n.keys.includes(key),
      `voice response contract is missing runtime key ${key} (crates/${path})`,
    );
  }
}
for (const locale of voiceI18n.supported_locales) {
  const messages = voiceI18n.messages?.[locale];
  assert(messages, `voice response contract is missing locale ${locale}`);
  assert(
    JSON.stringify(Object.keys(messages).sort()) === JSON.stringify([...voiceI18n.keys].sort()),
    `voice response locale ${locale} has a different key set`,
  );
  assert(
    Object.values(messages).every((message) => typeof message === 'string' && message.trim()),
    `voice response locale ${locale} contains an empty message`,
  );
  // Prices are published only on the site, so a message can never disagree with them.
  assert(
    Object.values(messages).every((message) => !/€|\d[.,]\d{2}(?!\d)/.test(message)),
    `voice response locale ${locale} quotes a price`,
  );
  assert(
    Object.values(messages).every((message) => !/google hd/i.test(message)),
    `voice response locale ${locale} offers the retired Google HD voice`,
  );
}

const voiceDisplay = readJson('contracts/voice-display-i18n.json');
assert(voiceDisplay.schema_version === 1, 'voice display contract schema must be version 1');
assertUnique(voiceDisplay.supported_locales, 'voice display locales');
assert(
  voiceDisplay.supported_locales.every((locale) => voiceDisplay.names?.[locale]),
  'voice display contract is missing a locale name map',
);

const gameContent = readJson('crates/vozen-discord/assets/game-content.json');
assert(gameContent.schema_version === 1, 'game content contract schema must be version 1');
const gameSections = Object.entries(gameContent).filter(
  ([key]) => key !== 'schema_version' && key !== 'generated_from',
);
assert(gameSections.length > 0, 'game content contract is empty');
assert(
  gameSections.every(([, value]) => value && typeof value === 'object'),
  'game content contract contains an invalid section',
);

console.log(
  `[check-rust-contracts] commands=${commands.public_commands.length}+${commands.owner_commands.length} ` +
    `schemaObjects=${schema.objects.length} locales=${voiceI18n.supported_locales.length} ` +
    `gameContent=${gameSections.length}`,
);
