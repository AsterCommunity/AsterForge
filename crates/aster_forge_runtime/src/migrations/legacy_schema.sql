-- create_runtime_leases_table postgres
CREATE TABLE IF NOT EXISTS "runtime_leases" ( "lease_id" varchar(191) NOT NULL PRIMARY KEY, "owner_id" varchar(191) NOT NULL, "expires_at" timestamp with time zone NOT NULL, "last_renewed_at" timestamp with time zone NOT NULL, "created_at" timestamp with time zone NOT NULL, "updated_at" timestamp with time zone NOT NULL )
-- create_runtime_leases_table mysql
CREATE TABLE IF NOT EXISTS `runtime_leases` ( `lease_id` varchar(191) NOT NULL PRIMARY KEY, `owner_id` varchar(191) NOT NULL, `expires_at` datetime(6) NOT NULL, `last_renewed_at` datetime(6) NOT NULL, `created_at` datetime(6) NOT NULL, `updated_at` datetime(6) NOT NULL )
-- create_runtime_leases_table sqlite
CREATE TABLE IF NOT EXISTS "runtime_leases" ( "lease_id" varchar(191) NOT NULL PRIMARY KEY, "owner_id" varchar(191) NOT NULL, "expires_at" timestamp_with_timezone_text NOT NULL, "last_renewed_at" timestamp_with_timezone_text NOT NULL, "created_at" timestamp_with_timezone_text NOT NULL, "updated_at" timestamp_with_timezone_text NOT NULL )
-- drop_runtime_leases_table postgres
DROP TABLE IF EXISTS "runtime_leases"
-- drop_runtime_leases_table mysql
DROP TABLE IF EXISTS `runtime_leases`
-- drop_runtime_leases_table sqlite
DROP TABLE IF EXISTS "runtime_leases"
