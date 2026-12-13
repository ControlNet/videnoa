# Worker, transport, app and desktop fixes from the agy review (2026-12-05)

Fixes for the group A items in `agy-review-verified-2026-12-05.md`. Decisions
that a later change could undo by accident:

- **Bearer limiter before the cache.** `Database::authenticate` checks the
  per-peer limiter before comparing the cached SHA-256 digest. This reverses
  part of `worker-bearer-auth-correction-2026-09-07.md` (see its dated note).
- **Tunnel connections must authenticate.** `tunnel::Server` gives each
  connection `AUTH_DEADLINE` (20 s) to authorize one stream, and closes a
  connection whose stream is rejected. Both rules apply only while the
  connection has never authorized a stream: after that, a rejected CONNECT
  (for example after a password rotation) leaves the connection and its live
  tunnels alone, as `authentication_rotation_and_shutdown_preserve_tcp_semantics`
  requires. Before closing, the server waits for `send.stopped()` so the 403
  reaches the client; `close()` drops unsent stream data.
- **Client retry.** `Client::tunnel` retries once on a fresh connection when a
  cached connection fails without a parsed tunnel status (including the 10 s
  timeout). It clears the slot but does not close the old connection, because
  other live tunnels may still use it.
- **Iroh self-teardown.** `PUT /api/config` and `DELETE /api/auth/password`
  answer 403 when they arrive through the iroh tunnel (`refuse_through_iroh`).
- **Shutdown.** `run_server` closes iroh together with the HTTP drain inside the
  2 s `HTTP_SHUTDOWN_GRACE`; desktop closes it after the job wait with a 2 s limit.
- **Workflow and model names** reject a leading Windows drive prefix (`C:x`),
  reusing `files::path::has_windows_drive_prefix`. Other colons stay allowed, so
  names like `Anime: 2x` still save on Linux.
- **Console redaction keeps colours.** The stderr layers go through
  `redacting_make_writer`, and the redactor skips ANSI colour codes around field
  names and values (`sgr_start_before` / `sgr_end_after`). Without that, a
  coloured `token=...` field is not matched.
- **Desktop origin** is `http://127.0.0.1:{port}`, not `localhost`.
