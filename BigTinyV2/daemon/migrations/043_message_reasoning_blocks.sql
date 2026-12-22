-- What an assistant message's reasoning must be sent back to its model as: a
-- JSON array of the provider's own blocks (Claude's signed thinking,
-- OpenRouter's reasoning_details, plain reasoning text). NULL when the
-- provider does not take reasoning back. `reasoning` stays the text shown to
-- the user. See `provider::reasoning_echo`.
ALTER TABLE messages ADD COLUMN reasoning_blocks TEXT;
