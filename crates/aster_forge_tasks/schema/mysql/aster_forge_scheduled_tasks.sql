-- Schema of aster_forge_scheduled_tasks as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
item KEY `idx_aster_forge_scheduled_tasks_next_run` (`next_run_at`)
item PRIMARY KEY (`task_id`)
item UNIQUE KEY `idx_aster_forge_scheduled_tasks_namespace_name` (`namespace`,`task_name`)
item `claim_expires_at` datetime(6) DEFAULT NULL
item `claim_owner_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `consecutive_failures` int NOT NULL DEFAULT '0'
item `created_at` datetime(6) NOT NULL
item `display_name` varchar(191) NOT NULL
item `failing_since` datetime(6) DEFAULT NULL
item `failure_severity` varchar(16) DEFAULT NULL
item `last_claimed_at` datetime(6) DEFAULT NULL
item `last_error_code` varchar(64) DEFAULT NULL
item `last_error` varchar(512) DEFAULT NULL
item `last_finished_at` datetime(6) DEFAULT NULL
item `last_summary` varchar(512) DEFAULT NULL
item `last_worked_at` datetime(6) DEFAULT NULL
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `next_run_at` datetime(6) NOT NULL
item `task_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `task_name` varchar(62) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_scheduled_tasks_next_run` (`next_run_at`)
item PRIMARY KEY (`task_id`)
item UNIQUE KEY `idx_aster_forge_scheduled_tasks_namespace_name` (`namespace`,`task_name`)
item `claim_expires_at` datetime(6) DEFAULT NULL
item `claim_owner_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `consecutive_failures` int NOT NULL DEFAULT '0'
item `created_at` datetime(6) NOT NULL
item `display_name` varchar(191) NOT NULL
item `failing_since` datetime(6) DEFAULT NULL
item `failure_severity` varchar(16) DEFAULT NULL
item `last_claimed_at` datetime(6) DEFAULT NULL
item `last_error_code` varchar(64) DEFAULT NULL
item `last_error` varchar(512) DEFAULT NULL
item `last_finished_at` datetime(6) DEFAULT NULL
item `last_summary` varchar(512) DEFAULT NULL
item `last_worked_at` datetime(6) DEFAULT NULL
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `next_run_at` datetime(6) NOT NULL
item `task_id` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `task_name` varchar(62) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
