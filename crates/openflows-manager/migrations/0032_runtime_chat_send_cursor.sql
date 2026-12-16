-- Opaque Coder message ID that was newest when the attempt was recorded. A
-- retry of an uncertain send only has to read messages appended after it,
-- instead of paging through the whole chat history.
-- NULL for attempts recorded before this column existed; those retries fall
-- back to a scan from the beginning of the history.
ALTER TABLE runtime_chat_send_attempts ADD COLUMN after_id TEXT;
