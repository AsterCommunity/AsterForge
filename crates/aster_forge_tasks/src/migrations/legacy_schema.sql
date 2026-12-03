-- create_scheduled_tasks_table postgres
CREATE TABLE IF NOT EXISTS "scheduled_tasks" ( "task_id" varchar(191) NOT NULL PRIMARY KEY, "namespace" varchar(64) NOT NULL, "task_name" varchar(128) NOT NULL, "display_name" varchar(191) NOT NULL, "next_run_at" timestamp with time zone NOT NULL, "claim_owner_id" varchar(191) NULL, "claim_expires_at" timestamp with time zone NULL, "last_claimed_at" timestamp with time zone NULL, "last_finished_at" timestamp with time zone NULL, "created_at" timestamp with time zone NOT NULL, "updated_at" timestamp with time zone NOT NULL )
-- create_scheduled_tasks_table mysql
CREATE TABLE IF NOT EXISTS `scheduled_tasks` ( `task_id` varchar(191) NOT NULL PRIMARY KEY, `namespace` varchar(64) NOT NULL, `task_name` varchar(128) NOT NULL, `display_name` varchar(191) NOT NULL, `next_run_at` datetime(6) NOT NULL, `claim_owner_id` varchar(191) NULL, `claim_expires_at` datetime(6) NULL, `last_claimed_at` datetime(6) NULL, `last_finished_at` datetime(6) NULL, `created_at` datetime(6) NOT NULL, `updated_at` datetime(6) NOT NULL )
-- create_scheduled_tasks_table sqlite
CREATE TABLE IF NOT EXISTS "scheduled_tasks" ( "task_id" varchar(191) NOT NULL PRIMARY KEY, "namespace" varchar(64) NOT NULL, "task_name" varchar(128) NOT NULL, "display_name" varchar(191) NOT NULL, "next_run_at" timestamp_with_timezone_text NOT NULL, "claim_owner_id" varchar(191) NULL, "claim_expires_at" timestamp_with_timezone_text NULL, "last_claimed_at" timestamp_with_timezone_text NULL, "last_finished_at" timestamp_with_timezone_text NULL, "created_at" timestamp_with_timezone_text NOT NULL, "updated_at" timestamp_with_timezone_text NOT NULL )
-- drop_scheduled_tasks_table postgres
DROP TABLE IF EXISTS "scheduled_tasks"
-- drop_scheduled_tasks_table mysql
DROP TABLE IF EXISTS `scheduled_tasks`
-- drop_scheduled_tasks_table sqlite
DROP TABLE IF EXISTS "scheduled_tasks"
-- create_scheduled_tasks_namespace_name_unique_index postgres
CREATE UNIQUE INDEX IF NOT EXISTS "idx_scheduled_tasks_namespace_name_unique" ON "scheduled_tasks" ("namespace", "task_name")
-- create_scheduled_tasks_namespace_name_unique_index mysql
CREATE UNIQUE INDEX `idx_scheduled_tasks_namespace_name_unique` ON `scheduled_tasks` (`namespace`, `task_name`)
-- create_scheduled_tasks_namespace_name_unique_index sqlite
CREATE UNIQUE INDEX IF NOT EXISTS "idx_scheduled_tasks_namespace_name_unique" ON "scheduled_tasks" ("namespace", "task_name")
-- create_scheduled_tasks_next_run_index postgres
CREATE INDEX IF NOT EXISTS "idx_scheduled_tasks_next_run" ON "scheduled_tasks" ("next_run_at")
-- create_scheduled_tasks_next_run_index mysql
CREATE INDEX `idx_scheduled_tasks_next_run` ON `scheduled_tasks` (`next_run_at`)
-- create_scheduled_tasks_next_run_index sqlite
CREATE INDEX IF NOT EXISTS "idx_scheduled_tasks_next_run" ON "scheduled_tasks" ("next_run_at")
