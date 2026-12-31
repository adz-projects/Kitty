-- The provider an "always allow" answer was given for. An app that limits what
-- each provider's model may do (`config.access`) names a scope, and an answer
-- given to one provider's model then says nothing about another's. NULL, on
-- every older rule and for an app without such limits, answers for all.
ALTER TABLE hitl_rules ADD COLUMN scope TEXT;
