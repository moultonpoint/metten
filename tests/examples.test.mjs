import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

test('bundled example strategies are valid format-2 strategy JSON', () => {
  for (const name of [
    'examples/learning.json',
    'examples/learning-tight-cap.json',
    'examples/reversal-2tick.json',
    'examples/reversal-2tick-exits.json',
    'examples/eth15m-reversal-2tick.json',
  ]) {
    const raw = fs.readFileSync(path.join(root, name), 'utf8');
    const parsed = JSON.parse(raw);
    assert.equal(parsed.format, 2);
    assert.equal(typeof parsed.name, 'string');
    assert.ok(Array.isArray(parsed.inputs) && parsed.inputs.length > 0);
    assert.ok(Array.isArray(parsed.purchase_options) && parsed.purchase_options.length > 0);
  }
});

test('the ETH example is the BTC reversal strategy on another series', () => {
  const read = (name) => JSON.parse(fs.readFileSync(path.join(root, 'examples', name), 'utf8'));
  const { series, name, ...rules } = read('eth15m-reversal-2tick.json');
  const { name: btcName, ...btcRules } = read('reversal-2tick.json');
  assert.equal(series, 'KXETH15M');
  assert.notEqual(name, btcName);
  assert.deepEqual(rules, btcRules);
});

test('the exits example is the reversal strategy with exits and nothing else changed', () => {
  const read = (name) => JSON.parse(fs.readFileSync(path.join(root, 'examples', name), 'utf8'));
  const { name, exits, ...rules } = read('reversal-2tick-exits.json');
  const { name: heldName, ...heldRules } = read('reversal-2tick.json');
  assert.notEqual(name, heldName);
  assert.deepEqual(rules, heldRules);
  assert.deepEqual(exits.map((exit) => exit.id), ['take_profit', 'stop_loss', 'reversal_faded']);
});

test('examples/btc15m-reversal-sample.jsonl contains valid version-1 observed frames', () => {
  const lines = fs
    .readFileSync(path.join(root, 'examples/btc15m-reversal-sample.jsonl'), 'utf8')
    .trim()
    .split('\n');
  assert.ok(lines.length >= 20, 'sample tape should span multiple observed frames');
  for (const line of lines) {
    const frame = JSON.parse(line);
    assert.equal(frame.v, 1);
    assert.equal(typeof frame.now_utc, 'number');
    assert.ok(Array.isArray(frame.open) && frame.open.length === 4);
  }
});

test('examples/paper-settings.example.json has required numeric string fields', () => {
  const raw = fs.readFileSync(path.join(root, 'examples/paper-settings.example.json'), 'utf8');
  const settings = JSON.parse(raw);
  for (const field of ['quantity', 'minimum_price', 'maximum_price', 'starting_balance', 'maximum_loss']) {
    assert.equal(typeof settings[field], 'string', `missing string field ${field}`);
  }
  assert.equal(typeof settings.resume_next_day, 'boolean');
});
