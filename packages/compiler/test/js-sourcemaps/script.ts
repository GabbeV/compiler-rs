import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { transform } from '@astrojs/compiler-rs';
import { TraceMap, originalPositionFor } from '@jridgewell/trace-mapping';
import { getPositionFor } from '../utils.ts';

describe('js-sourcemaps/script', () => {
	it('maps expressions after an inline script', async () => {
		const input = '<script is:inline>console.log(42)</script><p>{value}</p>';
		const { code, map } = await transform(input, { sourcemap: 'external' });
		const generated = getPositionFor(code, 'value');
		assert.ok(generated);
		const output = originalPositionFor(new TraceMap(map), generated);
		assert.equal(output.line, 1);
		assert.equal(output.column, input.indexOf('value'));
	});
});
