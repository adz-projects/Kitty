-- The documents a cartridge run was given (a JSON array of strings), so it
-- can be run again, as the same or another variant, without the app sending
-- them a second time.
ALTER TABLE cartridge_runs ADD COLUMN documents TEXT NOT NULL DEFAULT '[]';
