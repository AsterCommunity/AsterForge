-- Schema of aster_forge_audit_logs as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.audit/m20261204_000001_audit_logs (released)
-- released schema
item KEY `idx_aster_forge_audit_logs_action_created_id` (`action`,`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_action_created_user` (`action`,`created_at`,`user_id`)
item KEY `idx_aster_forge_audit_logs_action` (`action`)
item KEY `idx_aster_forge_audit_logs_created_at` (`created_at`)
item KEY `idx_aster_forge_audit_logs_created_id` (`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_entity_type_created_id` (`entity_type`,`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_user_created_id` (`user_id`,`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_user_id` (`user_id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_audit_logs_idempotency_key` (`idempotency_key`)
item `action` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `created_at` datetime(6) NOT NULL
item `details` text
item `entity_id` bigint DEFAULT NULL
item `entity_name` varchar(255) DEFAULT NULL
item `entity_type` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `idempotency_key` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `ip_address` varchar(128) DEFAULT NULL
item `request_digest` binary(32) NOT NULL
item `truncated` varchar(255) DEFAULT NULL
item `user_agent` varchar(512) DEFAULT NULL
item `user_id` bigint NOT NULL DEFAULT '0'
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_audit_logs_action_created_id` (`action`,`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_action_created_user` (`action`,`created_at`,`user_id`)
item KEY `idx_aster_forge_audit_logs_action` (`action`)
item KEY `idx_aster_forge_audit_logs_created_at` (`created_at`)
item KEY `idx_aster_forge_audit_logs_created_id` (`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_entity_type_created_id` (`entity_type`,`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_user_created_id` (`user_id`,`created_at`,`id`)
item KEY `idx_aster_forge_audit_logs_user_id` (`user_id`)
item PRIMARY KEY (`id`)
item UNIQUE KEY `idx_aster_forge_audit_logs_idempotency_key` (`idempotency_key`)
item `action` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `created_at` datetime(6) NOT NULL
item `details` text
item `entity_id` bigint DEFAULT NULL
item `entity_name` varchar(255) DEFAULT NULL
item `entity_type` varchar(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `idempotency_key` varchar(191) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin NOT NULL
item `ip_address` varchar(128) DEFAULT NULL
item `request_digest` binary(32) NOT NULL
item `truncated` varchar(255) DEFAULT NULL
item `user_agent` varchar(512) DEFAULT NULL
item `user_id` bigint NOT NULL DEFAULT '0'
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
