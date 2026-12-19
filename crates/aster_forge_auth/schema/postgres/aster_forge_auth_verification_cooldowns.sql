-- Schema of aster_forge_auth_verification_cooldowns as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.auth/m20261203_000001_verification_tokens (released)
-- entry com.astercosm.forge.auth/m20261203_000002_verification_cooldowns (released)
-- released schema
column available_at timestamp with time zone NOT NULL
column period_secs integer NOT NULL
column purpose character varying(128) NOT NULL COLLATE "C"
column slot smallint NOT NULL
column subject_digest character varying(64) NOT NULL COLLATE "C"
constraint "pk-aster_forge_auth_verification_cooldowns" PRIMARY KEY (subject_digest, purpose, period_secs, slot)
index CREATE INDEX idx_aster_forge_auth_verification_cooldowns_available_at ON public.aster_forge_auth_verification_cooldowns USING btree (available_at)
table r p 
-- current schema
column available_at timestamp with time zone NOT NULL
column period_secs integer NOT NULL
column purpose character varying(128) NOT NULL COLLATE "C"
column slot smallint NOT NULL
column subject_digest character varying(64) NOT NULL COLLATE "C"
constraint "pk-aster_forge_auth_verification_cooldowns" PRIMARY KEY (subject_digest, purpose, period_secs, slot)
index CREATE INDEX idx_aster_forge_auth_verification_cooldowns_available_at ON public.aster_forge_auth_verification_cooldowns USING btree (available_at)
table r p 
