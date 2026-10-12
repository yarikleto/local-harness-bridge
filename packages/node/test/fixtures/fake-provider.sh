#!/bin/sh
# Provider fixture uses only system tools: the native core never needs Node.js.
if [ "$1" = auth ]; then
  printf '%s\n' '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
  exit 0
fi
if [ "$1" = login ]; then
  printf '%s\n' 'Logged in using ChatGPT' >&2
  exit 0
fi
cat >/dev/null
if [ "$FAKE_FORMAT" = codex ]; then
  printf '%s\n' '{"type":"thread.started","thread_id":"00000000-0000-4000-8000-000000000001"}'
  printf '%s\n' '{"type":"turn.started"}'
else
  printf '%s\n' '{"type":"system","subtype":"init","session_id":"00000000-0000-4000-8000-000000000001","model":"fake-model","apiKeySource":"none"}'
fi
if [ "$FAKE_MODE" = hang ]; then
  exec sleep 60
fi
if [ "$FAKE_FORMAT" = codex ]; then
  printf '%s\n' '{"type":"item.completed","item":{"id":"answer","type":"agent_message","text":"native SDK verified"}}'
  printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":2,"cached_input_tokens":0}}'
else
  printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"native SDK verified"}]}}'
  printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"session_id":"00000000-0000-4000-8000-000000000001","result":"native SDK verified","usage":{"input_tokens":1,"output_tokens":2},"total_cost_usd":0}'
fi
