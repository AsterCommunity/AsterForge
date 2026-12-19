-- Schema of aster_forge_runtime_leases as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.runtime/m20261204_000001_runtime_leases (released)
-- released schema
column created_at timestamp with time zone NOT NULL
column expires_at timestamp with time zone NOT NULL
column generation bigint NOT NULL DEFAULT 0
column last_renewed_at timestamp with time zone NOT NULL
column lease_id character varying(191) NOT NULL COLLATE "C"
column owner_id character varying(191) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_runtime_leases_pkey PRIMARY KEY (lease_id)
table r p 
-- current schema
column created_at timestamp with time zone NOT NULL
column expires_at timestamp with time zone NOT NULL
column generation bigint NOT NULL DEFAULT 0
column last_renewed_at timestamp with time zone NOT NULL
column lease_id character varying(191) NOT NULL COLLATE "C"
column owner_id character varying(191) NOT NULL COLLATE "C"
column updated_at timestamp with time zone NOT NULL
constraint aster_forge_runtime_leases_pkey PRIMARY KEY (lease_id)
table r p 
