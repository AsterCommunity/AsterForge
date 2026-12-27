-- Schema of aster_forge_system_config_lock as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.config/m20261204_000001_system_config (released)
-- entry com.astercosm.forge.config/m20261223_000001_system_config_lock (released)
-- released schema
column id bigint NOT NULL IDENTITY d
column name character varying(128) NOT NULL COLLATE "C"
constraint aster_forge_system_config_lock_pkey PRIMARY KEY (id)
index CREATE UNIQUE INDEX idx_aster_forge_system_config_lock_name_unique ON public.aster_forge_system_config_lock USING btree (name)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
-- current schema
column id bigint NOT NULL IDENTITY d
column name character varying(128) NOT NULL COLLATE "C"
constraint aster_forge_system_config_lock_pkey PRIMARY KEY (id)
index CREATE UNIQUE INDEX idx_aster_forge_system_config_lock_name_unique ON public.aster_forge_system_config_lock USING btree (name)
sequence id bigint start 1 increment 1 min 1 max 9223372036854775807 cache 1
table r p 
