-- Schema of aster_forge_mail_outbox as test_support::capture_schema reports it, after the entries below.
-- Generated: ASTER_FORGE_UPDATE_SCHEMA_SNAPSHOTS=1. Entries marked (released) shipped; the release workflow marks them
-- and records the released schema, which never changes.
-- entry com.astercosm.forge.mail/m20261204_000001_mail_outbox (released)
-- released schema
item KEY `idx_aster_forge_mail_outbox_due` (`status`,`next_attempt_at`,`created_at`)
item KEY `idx_aster_forge_mail_outbox_processing` (`status`,`processing_started_at`,`created_at`)
item KEY `idx_aster_forge_mail_outbox_sent_at` (`sent_at`)
item PRIMARY KEY (`id`)
item `attempt_count` int NOT NULL DEFAULT '0'
item `created_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `last_error` text
item `next_attempt_at` datetime(6) NOT NULL
item `payload_json` text NOT NULL
item `processing_started_at` datetime(6) DEFAULT NULL
item `sent_at` datetime(6) DEFAULT NULL
item `state_version` bigint NOT NULL DEFAULT '0'
item `status` varchar(16) NOT NULL
item `template_code` varchar(64) NOT NULL
item `to_address` varchar(255) NOT NULL
item `to_name` varchar(255) DEFAULT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
-- current schema
item KEY `idx_aster_forge_mail_outbox_due` (`status`,`next_attempt_at`,`created_at`)
item KEY `idx_aster_forge_mail_outbox_processing` (`status`,`processing_started_at`,`created_at`)
item KEY `idx_aster_forge_mail_outbox_sent_at` (`sent_at`)
item PRIMARY KEY (`id`)
item `attempt_count` int NOT NULL DEFAULT '0'
item `created_at` datetime(6) NOT NULL
item `id` bigint NOT NULL AUTO_INCREMENT
item `last_error` text
item `next_attempt_at` datetime(6) NOT NULL
item `payload_json` text NOT NULL
item `processing_started_at` datetime(6) DEFAULT NULL
item `sent_at` datetime(6) DEFAULT NULL
item `state_version` bigint NOT NULL DEFAULT '0'
item `status` varchar(16) NOT NULL
item `template_code` varchar(64) NOT NULL
item `to_address` varchar(255) NOT NULL
item `to_name` varchar(255) DEFAULT NULL
item `updated_at` datetime(6) NOT NULL
options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci
