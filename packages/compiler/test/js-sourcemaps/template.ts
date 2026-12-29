import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { transform } from '@astrojs/compiler-rs';
import { TraceMap, originalPositionFor } from '@jridgewell/trace-mapping';
import { getPositionFor, testJSSourcemap } from '../utils.ts';

describe('js-sourcemaps/template', () => {
	it('template expression basic', async () => {
		const input = '<div>{nonexistent}</div>';

		const output = await testJSSourcemap(input, 'nonexistent');
		assert.deepStrictEqual(output, {
			source: 'index.astro',
			line: 1,
			column: 6,
			name: null,
		});
	});

	it('template expression has dot', async () => {
		const input = '<div>{console.log(hey)}</div>';
		const output = await testJSSourcemap(input, 'log');
		assert.deepStrictEqual(output, {
			source: 'index.astro',
			line: 1,
			column: 14,
			name: null,
		});
	});

	it('template expression with addition', async () => {
		const input = `{"hello" + hey}`;
		const output = await testJSSourcemap(input, 'hey');
		assert.deepStrictEqual(output, {
			source: 'index.astro',
			line: 1,
			column: 11,
			name: null,
		});
	});

	it('maps an undefined component reference after static HTML to its tag', async () => {
		const input = '<div>\n  <span>Hello</span>\n  <Missing />\n</div>';
		const { code, map } = await transform(input, { sourcemap: 'external' });
		const generated = getPositionFor(code, 'Missing,');
		assert.ok(generated);
		const original = originalPositionFor(new TraceMap(map), generated);
		assert.equal(original.line, 3);
		assert.equal(original.column, 3);
	});

	it('maps runtime calls to their attributes', async () => {
		const input = '<div>\n  <p title={title} {...attrs} set:html={html} />\n</div>';
		const { code, map } = await transform(input, { sourcemap: 'external' });
		const tracer = new TraceMap(map);
		for (const [call, attribute] of [
			['$$addAttribute(', 'title='],
			['$$spreadAttributes(', '{...'],
			['$$unescapeHTML(', 'set:html'],
		]) {
			const generated = getPositionFor(code, call);
			assert.ok(generated);
			const { line, column } = originalPositionFor(tracer, generated);
			assert.deepStrictEqual({ line, column }, getPositionFor(input, attribute));
		}
	});

	it('complex template expression', async () => {
		const input = `{[].map(ITEM => {
v = "what";
return <div>{ITEMS}</div>
})}`;
		const item = await testJSSourcemap(input, 'ITEM');
		const items = await testJSSourcemap(input, 'ITEMS');
		assert.deepStrictEqual(item, {
			source: 'index.astro',
			name: null,
			line: 1,
			column: 8,
		});
		assert.deepStrictEqual(items, {
			source: 'index.astro',
			name: null,
			line: 3,
			column: 13,
		});
	});
});
