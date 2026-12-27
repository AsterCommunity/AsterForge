-- Schema of aster_forge_system_config as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.config/m20261204_000001_system_config (released)
-- entry com.astercosm.forge.config/m20261223_000001_system_config_lock (released)
-- released schema
column category character varying(64) NOT NULL
column description character varying(512) NOT NULL
column id bigint NOT NULL IDENTITY d
column is_sensitive boolean NOT NULL DEFAULT false
column key character varying(128) NOT NULL COLLATE "C"
column namespace character varying(64) NOT NULL DEFAULT ''::character varying
column requires_restart boolean NOT NULL DEFAULT false
column source character varying(16) NOT NULL DEFAULT 'system'::character varying
column updated_at timestamp with time zone NOT NULL
column updated_by bigint
column value text NOT NULL
column value_type character varying(32) NOT NULL DEFAULT 'string'::character varying
column visibility character varying(16) NOT NULL DEFAULT 'private'::character varying
constraint aster_forge_system_config_pkey PRIMARY KEY (id)
index CREATE UNIQUE INDEX idx_aster_forge_system_config_key_unique ON public.aster_forge_system_config USING btree (key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column category character varying(64) NOT NULL
column description character varying(512) NOT NULL
column id bigint NOT NULL IDENTITY d
column is_sensitive boolean NOT NULL DEFAULT false
column key character varying(128) NOT NULL COLLATE "C"
column namespace character varying(64) NOT NULL DEFAULT ''::character varying
column requires_restart boolean NOT NULL DEFAULT false
column source character varying(16) NOT NULL DEFAULT 'system'::character varying
column updated_at timestamp with time zone NOT NULL
column updated_by bigint
column value text NOT NULL
column value_type character varying(32) NOT NULL DEFAULT 'string'::character varying
column visibility character varying(16) NOT NULL DEFAULT 'private'::character varying
constraint aster_forge_system_config_pkey PRIMARY KEY (id)
index CREATE UNIQUE INDEX idx_aster_forge_system_config_key_unique ON public.aster_forge_system_config USING btree (key)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
