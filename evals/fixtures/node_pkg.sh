#!/usr/bin/env bash
set -euo pipefail
cat > package.json <<'EOF'
{ "name": "slugify-kit", "version": "1.0.0", "type": "module", "scripts": { "test": "node --test" } }
EOF
cat > slugify.js <<'EOF'
export function slugify(input) {
  return input.trim().toLowerCase().replace(/\s+/g, '-');
}
EOF
cat > slugify.test.js <<'EOF'
import test from 'node:test';
import assert from 'node:assert/strict';
import { slugify } from './slugify.js';

test('basic', () => assert.equal(slugify('Hello World'), 'hello-world'));
EOF
