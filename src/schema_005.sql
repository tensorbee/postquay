-- Local journal schema 5 (F-023): the remote sequence of an accepted message.
--
-- A remote send commits only an outbox row with state 'queued' and a client
-- message_id; the server assigns the channel sequence when it commits the
-- message. `remote_seq` records that sequence after the worker reports the
-- accepted receipt. It stays NULL for a queued or uncertain row, for a local
-- send (whose sequence lives in the local events table) and for every
-- pre-migration row. No sidecar file and no server session is persisted.

ALTER TABLE outbox ADD COLUMN remote_seq INTEGER;
