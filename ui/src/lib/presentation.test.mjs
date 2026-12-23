import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { countryCode } from './country.ts';
import { contrast, secondaryColor } from './look.ts';
import { redact } from './redact.ts';

test('country names match whole words in any script', () => {
  for (const name of ['Lausanne', 'Jerusalem', 'xUSA', 'СШАя', '海USA']) {
    assert.equal(countryCode(name), null, name);
  }
  assert.equal(countryCode('Fast USA-1'), 'US');
  assert.equal(countryCode('узел США #3'), 'US');
  assert.equal(countryCode('NL-01'), 'NL');
});

test('reports mask addresses, display names and complete IPv6 subscription links', () => {
  const source = '12:30:59 dial tcp [2a01:4f8:c0c:1234::7]:443 using Proxy[Home server]';
  assert.equal(redact(source), '12:30:59 dial tcp [<address>]:443 using Proxy[<server>]');
  assert.equal(redact('IPv6 2001:DB8:0:1:2:3:4:5 / ::ffff:203.0.113.1'), 'IPv6 <address> / <address>');
  assert.equal(redact('12:30:59[2607:f8b0:4005:805:0:0:192.168.1.1]:443'), '12:30:59[<address>]:443');
  assert.equal(redact('2607:f8b0:4005:805:0:0:203.0.113.1 12:31:00.123'), '<address> 12:31:00.123');
  assert.equal(redact('https://[2001:db8::1]/private?key=example'), '<https link>');
  assert.equal(redact('Home server 192.168.1.1 203.0.113.1', [], ['Home server']), '<server> 192.168.1.1 <address>');
});

test('faint text reaches 4.5:1 on built-in panels and window backgrounds', () => {
  const css = readFileSync(new URL('../app.css', import.meta.url), 'utf8');
  const themes = [...css.matchAll(/\[data-theme='([^']+)'\]\s*\{([^}]+)\}/g)];
  assert.ok(themes.length >= 12);
  for (const [, name, body] of themes) {
    if (!body.includes('--faint:')) continue;
    const color = (key) => body.match(new RegExp('--' + key + ': (#[0-9a-f]{6})'))?.[1];
    for (const surface of ['win', 'panel']) {
      const bg = color(surface) ?? (name === 'night' ? '#08080c' : null);
      assert.ok(contrast(color('faint'), bg) >= 4.5, name + ' ' + surface);
    }
  }
  for (const [fg, bg] of [['#fff', '#303849'], ['#444', '#fff'], ['#777', '#000']]) {
    assert.ok(contrast(secondaryColor(fg, bg, 40), bg) >= 4.5);
  }
});
