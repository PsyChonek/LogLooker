import assert from 'node:assert/strict';
import test from 'node:test';
import { maskToken } from '../src/utils/agentBridge.ts';

test('the token in the connect command is hidden', () => {
  const command =
    'claude mcp add --transport http loglooker http://127.0.0.1:47821/mcp --header "Authorization: Bearer abc123-_XYZ"';
  const masked = maskToken(command);
  assert.equal(
    masked,
    'claude mcp add --transport http loglooker http://127.0.0.1:47821/mcp --header "Authorization: Bearer ****"',
  );
  assert.ok(!masked.includes('abc123'));
});

test('a command without a token is left alone', () => {
  assert.equal(maskToken('claude mcp list'), 'claude mcp list');
});
