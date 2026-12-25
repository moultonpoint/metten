import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

test('examples/learning.json is valid format-2 strategy JSON', () => {
  const raw = fs.readFileSync(path.join(root, 'examples/learning.json'), 'utf8');
  const parsed = JSON.parse(raw);
  assert.equal(parsed.format, 2);
  assert.equal(typeof parsed.name, 'string');
  assert.ok(Array.isArray(parsed.inputs) && parsed.inputs.length > 0);
  assert.ok(Array.isArray(parsed.purchase_options) && parsed.purchase_options.length > 0);
});

test('examples/paper-settings.example.json has required numeric string fields', () => {
  const raw = fs.readFileSync(path.join(root, 'examples/paper-settings.example.json'), 'utf8');
  const settings = JSON.parse(raw);
  for (const field of ['quantity', 'minimum_price', 'maximum_price', 'starting_balance', 'maximum_loss']) {
    assert.equal(typeof settings[field], 'string', `missing string field ${field}`);
  }
  assert.equal(typeof settings.resume_next_day, 'boolean');
});
