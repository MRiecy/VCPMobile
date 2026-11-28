-- Track device-local PDF/document extractor version without modifying sync DTOs or fingerprints.
-- 0 = legacy/unversioned row; 2 = pdf_oxide v2 Markdown + four-quadrant page signals.
ALTER TABLE attachments ADD COLUMN extraction_version INTEGER NOT NULL DEFAULT 0;
