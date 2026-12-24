import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

const unit = readFileSync(
  new URL('../deploy/encryption/vozen-encrypted-runtime.service', import.meta.url),
  'utf8',
).replaceAll('\r\n', '\n');

function section(name) {
  const body = unit.split(`[${name}]\n`)[1]?.split('\n[')[0] ?? '';
  return Object.fromEntries(
    body
      .split('\n')
      .filter((line) => line.includes('=') && !line.startsWith('#'))
      .map((line) => [line.slice(0, line.indexOf('=')), line.slice(line.indexOf('=') + 1)]),
  );
}

describe('encrypted runtime unit', () => {
  it('never stops retrying and spaces the attempts out', () => {
    expect(section('Unit')).toMatchObject({ StartLimitIntervalSec: '0' });
    expect(section('Unit')).not.toHaveProperty('StartLimitBurst');
    const service = section('Service');
    expect(service).toMatchObject({ Restart: 'always', RestartSec: '10' });
    expect(Number(service.RestartSteps)).toBeGreaterThan(0);
    expect(Number(service.RestartMaxDelaySec)).toBeGreaterThan(Number(service.RestartSec));
  });
});
