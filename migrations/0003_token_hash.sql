-- API tokens are stored as SHA-256 hashes (api_tokens.token holds the hex digest). `hint` keeps the last
-- four characters so the list can tell tokens apart. Tokens created before this change stop working
-- and must be recreated.
ALTER TABLE api_tokens ADD COLUMN hint TEXT NOT NULL DEFAULT '';
DELETE FROM api_tokens WHERE length(token) <> 64;
