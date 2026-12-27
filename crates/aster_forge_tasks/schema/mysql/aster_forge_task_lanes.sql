-- Schema of aster_forge_task_lanes as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000001_tasks (released)
-- entry com.astercosm.forge.tasks/m20261211_000002_task_lanes (released)
-- entry com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events (released)
-- released schema
item PRIMARY KEY (`namespace`,`lane`)
item `lane` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item PRIMARY KEY (`namespace`,`lane`)
item `lane` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `namespace` varchar(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
