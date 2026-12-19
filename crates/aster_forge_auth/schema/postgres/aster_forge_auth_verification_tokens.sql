-- Schema of aster_forge_auth_verification_tokens as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth/m20261203_000001_verification_tokens (released)
-- entry com.astercosm.forge.auth/m20261203_000002_verification_cooldowns (released)
-- released schema
column attempts_left smallint NOT NULL
column binding character varying(320)
column consumed_at timestamp with time zone
column expires_at timestamp with time zone NOT NULL
column issue_id character varying(32) NOT NULL COLLATE "C"
column issued_at timestamp with time zone NOT NULL
column kind character varying(8) NOT NULL COLLATE "C"
column purpose character varying(128) NOT NULL COLLATE "C"
column subject character varying(191) NOT NULL COLLATE "C"
column target character varying(320)
column token_hash character varying(64) NOT NULL COLLATE "C"
constraint "pk-aster_forge_auth_verification_tokens" PRIMARY KEY (subject, purpose)
index CREATE INDEX idx_aster_forge_auth_verification_tokens_expires_at ON public.aster_forge_auth_verification_tokens USING btree (expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_verification_tokens_token_hash ON public.aster_forge_auth_verification_tokens USING btree (token_hash)
table r p 
-- current schema
column attempts_left smallint NOT NULL
column binding character varying(320)
column consumed_at timestamp with time zone
column expires_at timestamp with time zone NOT NULL
column issue_id character varying(32) NOT NULL COLLATE "C"
column issued_at timestamp with time zone NOT NULL
column kind character varying(8) NOT NULL COLLATE "C"
column purpose character varying(128) NOT NULL COLLATE "C"
column subject character varying(191) NOT NULL COLLATE "C"
column target character varying(320)
column token_hash character varying(64) NOT NULL COLLATE "C"
constraint "pk-aster_forge_auth_verification_tokens" PRIMARY KEY (subject, purpose)
index CREATE INDEX idx_aster_forge_auth_verification_tokens_expires_at ON public.aster_forge_auth_verification_tokens USING btree (expires_at)
index CREATE UNIQUE INDEX idx_aster_forge_auth_verification_tokens_token_hash ON public.aster_forge_auth_verification_tokens USING btree (token_hash)
table r p 
