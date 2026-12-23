-- Whether a tool-result message is a failed call. The engine has always known
-- (the live stream says so) but stored only the text, which a client reloading
-- the chat had to guess from. NULL on other rows and on rows older than this.
ALTER TABLE messages ADD COLUMN tool_failed BOOLEAN;
