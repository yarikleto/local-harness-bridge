# Protocol fixtures

These Claude Code and Codex transcripts exercise real provider event shapes,
successful replies, tool calls, permissions, session resumption, and error handling.
They are sanitized before being committed.

- Session, record, hook, message, tool, request, and network trace identifiers are
  deterministic synthetic values. References remain consistent across events and
  resumed sessions.
- Filesystem and socket paths use generic fixture locations. Personal plugins,
  skills, commands, connected services, and memory locations are removed.
- Opaque thinking signatures are replaced with nonempty synthetic placeholders.
  Thinking text and signature-only blocks retain their original protocol shape.
- Test prompts, outputs, errors, usage, and timing fields remain intact. Invalid
  API keys in authentication fixtures are deliberately fake.

Before adding another capture, remove credentials and personal configuration,
replace identifiers consistently, and run the Claude and Codex parser tests. Do
not commit authentication files, full provider logs, or unsanitized session data.
