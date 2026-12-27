-- Schema of aster_forge_tasks as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
item KEY `idx_aster_forge_tasks_due` (`namespace`,`status`,`next_run_at`)
item KEY `idx_aster_forge_tasks_finished` (`namespace`,`finished_at`)
item KEY `idx_aster_forge_tasks_lease` (`namespace`,`status`,`lease_expires_at`)
item KEY `idx_aster_forge_tasks_quarantined` (`namespace`,`quarantined_at`)
item KEY `idx_aster_forge_tasks_subject` (`namespace`,`subject`,`id`)
item KEY `idx_aster_forge_tasks_target` (`namespace`,`kind`,`target`,`id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_tasks_dedupe` (`namespace`,`dedupe_key`)
item `attempt_count` int NOT NULL
item `claimed_by` varchar(40) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `created_at` datetime(6) NOT NULL
item `dedupe_key` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `display_name` varchar(512) NOT NULL
item `error_code` varchar(64) DEFAULT NULL
item `failure_retry` varchar(8) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `finished_at` datetime(6) DEFAULT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `kind` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `last_error` mediumtext
item `last_heartbeat_at` datetime(6) DEFAULT NULL
item `lease_expires_at` datetime(6) DEFAULT NULL
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `next_run_at` datetime(6) NOT NULL
item `payload_json` mediumtext NOT NULL
item `processing_started_at` datetime(6) DEFAULT NULL
item `processing_token` bigint NOT NULL
item `progress_current` bigint NOT NULL
item `progress_total` bigint NOT NULL
item `quarantined_at` datetime(6) DEFAULT NULL
item `quarantined_for` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `result_json` mediumtext
item `started_at` datetime(6) DEFAULT NULL
item `state_json` mediumtext
item `status_text` varchar(255) DEFAULT NULL
item `status` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `steps_json` mediumtext
item `subject` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `target` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_tasks_due` (`namespace`,`status`,`next_run_at`)
item KEY `idx_aster_forge_tasks_finished` (`namespace`,`finished_at`)
item KEY `idx_aster_forge_tasks_lease` (`namespace`,`status`,`lease_expires_at`)
item KEY `idx_aster_forge_tasks_quarantined` (`namespace`,`quarantined_at`)
item KEY `idx_aster_forge_tasks_subject` (`namespace`,`subject`,`id`)
item KEY `idx_aster_forge_tasks_target` (`namespace`,`kind`,`target`,`id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_tasks_dedupe` (`namespace`,`dedupe_key`)
item `attempt_count` int NOT NULL
item `claimed_by` varchar(40) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `created_at` datetime(6) NOT NULL
item `dedupe_key` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `display_name` varchar(512) NOT NULL
item `error_code` varchar(64) DEFAULT NULL
item `failure_retry` varchar(8) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `finished_at` datetime(6) DEFAULT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `kind` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `last_error` mediumtext
item `last_heartbeat_at` datetime(6) DEFAULT NULL
item `lease_expires_at` datetime(6) DEFAULT NULL
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `next_run_at` datetime(6) NOT NULL
item `payload_json` mediumtext NOT NULL
item `processing_started_at` datetime(6) DEFAULT NULL
item `processing_token` bigint NOT NULL
item `progress_current` bigint NOT NULL
item `progress_total` bigint NOT NULL
item `quarantined_at` datetime(6) DEFAULT NULL
item `quarantined_for` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `result_json` mediumtext
item `started_at` datetime(6) DEFAULT NULL
item `state_json` mediumtext
item `status_text` varchar(255) DEFAULT NULL
item `status` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `steps_json` mediumtext
item `subject` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `target` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin DEFAULT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
