-- Server schema 018: find the transfers in a channel without reading the rest
-- of its history. The coordination view asks which moved work must still be
-- reconciled, and transfers are a small part of a channel's events.
CREATE INDEX events_work_transferred
    ON events(channel_id, seq) WHERE kind = 'work_transferred';
