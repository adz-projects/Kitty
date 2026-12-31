-- A message said while the app had memory off for the model answering
-- (`config.access`): the learn pass, which reads chats long after their turns,
-- leaves it out. Per message, since a chat can move between providers.
ALTER TABLE messages ADD COLUMN no_learn BOOLEAN NOT NULL DEFAULT 0;
