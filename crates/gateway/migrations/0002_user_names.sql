-- What an admin calls the user, to tell users apart. Written by hand in the
-- gateway's own screen, never taken from the sign-in provider.
ALTER TABLE users ADD COLUMN name text CHECK (char_length(name) BETWEEN 1 AND 40);
