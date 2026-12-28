-- Migration 0108: 附件上下文隐藏开关（小眼睛）
ALTER TABLE message_attachments
    ADD COLUMN hidden_in_context INTEGER NOT NULL DEFAULT 0;
