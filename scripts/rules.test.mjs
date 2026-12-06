import assert from 'node:assert/strict';
import test from 'node:test';
import { coveringRules, readRuleFile, sameRules, writeRuleFile } from '../ui/src/lib/rulelist.ts';

const rule = (kind, value, target = 'DIRECT', extra = {}) => ({ kind, value, target, ...extra });

test('rules file preserves all 300 rules in order, even interleaved groups and unfamiliar targets', () => {
  const rules = Array.from({ length: 300 }, (_, i) => rule('domain', `host${i % 95}.example`, i % 2 ? 'REJECT' : 'server:東京/02', {
    ...(i % 4 === 3 ? { disabled: true } : {}),
    ...(i % 7 === 0 ? { server: 'server:p1/' + 'a'.repeat(43) + '/Sample node' } : {}),
    note: `Проверка ${i}\n记住此规则 ←`,
    ...(i % 5 === 0 ? {} : { group: i % 2 ? 'Work' : 'Media' }),
  }));
  const text = writeRuleFile(rules);
  assert.deepEqual(readRuleFile('\uFEFF' + text), rules);
  assert.equal(writeRuleFile(readRuleFile(text)), text);
  assert.deepEqual(readRuleFile(writeRuleFile([])), []);
  assert.equal(
    writeRuleFile([{ group: 'Work', disabled: false, value: 'a.example', target: 'DIRECT', kind: 'domain' }]),
    writeRuleFile([rule('domain', 'a.example', 'DIRECT', { group: 'Work' })]),
  );
  assert.ok(sameRules([rule('domain', 'a.example', 'DIRECT', { note: 'note', group: 'Work' })], [
    { group: 'Work', disabled: false, note: 'note', kind: 'domain', target: 'DIRECT', value: 'a.example' },
  ]));
});

test('rule files reject malformed rows and newer versions without a partial import', () => {
  assert.throws(() => readRuleFile('{"kova_rules":2,"rules":[]}'), /newer/);
  assert.throws(() => readRuleFile('{"kova_backup":1,"rules":[]}'), /invalid/);
  for (const bad of [null, {}, { ...rule('domain', 'ok.example'), disabled: 'true' }, { ...rule('domain', 'ok.example'), server: 42 }, rule('unknown', 'value')]) {
    const text = JSON.stringify({ kova_rules: 1, rules: [rule('domain', 'ok.example'), bad] });
    assert.throws(() => readRuleFile(text), /invalid/);
  }
});

test('domain coverage needs an earlier, enabled terminal rule and a label boundary', () => {
  const rules = [
    rule('domain', 'other.example'),
    rule('domain-suffix', 'example.com', 'PASS'),
    rule('domain-suffix', 'example.com', 'Profile group'),
    rule('domain-suffix', 'example.com', 'DIRECT', { disabled: true }),
    rule('domain-suffix', 'other.example'),
    rule('domain', 'sub.example.com'),
    rule('domain-suffix', 'sub.example.com'),
    rule('domain-suffix', 'Example.COM'),
    rule('domain', 'badexample.com'),
    rule('domain', 'two.example.com', 'REJECT', { disabled: true }),
    rule('domain', 'sub.example.com'),
    rule('domain', 'two.example.com'),
    rule('domain', 'example.com.'),
    rule('domain-keyword', 'example.com'),
    rule('domain', '[2001:db8::1]'),
  ];
  assert.deepEqual(coveringRules(rules, false), [
    undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined,
    undefined, 5, 7, undefined, undefined, undefined,
  ]);
  const proxy = [rule('domain-suffix', 'example.com', 'Proxy'), rule('domain', 'example.com')];
  assert.deepEqual(coveringRules(proxy, false), [undefined, undefined]);
  assert.deepEqual(coveringRules(proxy, true), [undefined, 0]);
});

test('IP coverage checks containment, prefix lengths and address families', () => {
  const ranges = [
    '192.0.2.192/26', '192.0.2.193/32', '192.0.2.64/26', '192.0.2.160/25', '192.0.2.1/32',
    '2001:db8:0:1::1/48', '2001:0DB8:0:4::/64', '2001:db8:1::/48', '2001:db8::/32',
    '::ffff:c000:201/128', '192.0.2.1/033', '192.0.02.1/32', '192.0.2.1/33', '2001:::1/128',
  ];
  assert.deepEqual(coveringRules(ranges.map((value) => rule('ip-cidr', value)), true), [
    undefined, 0, undefined, undefined, undefined, undefined, 5, undefined, undefined,
    undefined, undefined, undefined, undefined, undefined,
  ]);
  const mixed = [rule('ip-cidr', '0.0.0.0/0'), rule('ip-cidr', '::/0'), rule('domain', 'a.example')];
  assert.deepEqual(coveringRules(mixed, true), [undefined, undefined, undefined]);
});
