-- Schema of aster_forge_scheduled_task_events as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
item KEY `idx_aster_forge_scheduled_task_events_finished` (`namespace`,`finished_at`)
item KEY `idx_aster_forge_scheduled_task_events_namespace` (`namespace`,`id`)
item PRIMARY KEY (`id`)
item `error_code` varchar(64) DEFAULT NULL
item `error` varchar(512) DEFAULT NULL
item `event` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `failures` int DEFAULT NULL
item `finished_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `started_at` datetime(6) NOT NULL
item `summary` varchar(512) DEFAULT NULL
item `task_name` varchar(62) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_scheduled_task_events_finished` (`namespace`,`finished_at`)
item KEY `idx_aster_forge_scheduled_task_events_namespace` (`namespace`,`id`)
item PRIMARY KEY (`id`)
item `error_code` varchar(64) DEFAULT NULL
item `error` varchar(512) DEFAULT NULL
item `event` varchar(16) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `failures` int DEFAULT NULL
item `finished_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `started_at` datetime(6) NOT NULL
item `summary` varchar(512) DEFAULT NULL
item `task_name` varchar(62) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
