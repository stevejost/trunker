-- The subject is the sign-in provider's opaque user ID. Nothing else that
-- identifies a person belongs in these tables: no email, no name.
CREATE TABLE users (
    subject text PRIMARY KEY,
    role text NOT NULL CHECK (role IN ('listener', 'operator', 'admin'))
);

-- Version 0 means "no profile yet" on the wire, so it is never stored.
CREATE TABLE profiles (
    subject text PRIMARY KEY REFERENCES users (subject),
    version bigint NOT NULL CHECK (version >= 1),
    settings jsonb NOT NULL
);
