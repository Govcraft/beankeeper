-- The audit rows already present belong to ledgers that could close without a
-- certificate. Recording the boundary preserves all their original hashes.
CREATE TABLE period_certificate_epoch (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    last_legacy_event INTEGER NOT NULL CHECK (last_legacy_event >= 0)
);
INSERT INTO period_certificate_epoch
SELECT 1, COALESCE(MAX(id), 0) FROM audit_log;

CREATE TRIGGER protect_period_certificate_epoch_insert BEFORE INSERT ON period_certificate_epoch
BEGIN SELECT RAISE(ABORT, 'the period certificate migration boundary is immutable'); END;
CREATE TRIGGER protect_period_certificate_epoch_update BEFORE UPDATE ON period_certificate_epoch
BEGIN SELECT RAISE(ABORT, 'the period certificate migration boundary is immutable'); END;
CREATE TRIGGER protect_period_certificate_epoch_delete BEFORE DELETE ON period_certificate_epoch
BEGIN SELECT RAISE(ABORT, 'the period certificate migration boundary is immutable'); END;

CREATE TRIGGER require_period_close_certificate BEFORE INSERT ON audit_log
WHEN NEW.entity = 'period' AND NEW.action = 'period_close'
 AND (
    json_type(NEW.after, '$.close_certificate') IS NOT 'object'
    OR json_type(NEW.after, '$.close_certificate.balances') IS NOT 'array'
    OR json_type(NEW.after, '$.close_certificate.trial_totals') IS NOT 'array'
    OR json_extract(NEW.after, '$.close_certificate.cutoff') IS NOT json_extract(NEW.after, '$.closed_through')
    OR json_extract(NEW.after, '$.close_certificate.audit_head') IS NOT NEW.prev_hash
 )
BEGIN SELECT RAISE(ABORT, 'a period close requires a certificate bound to its audit snapshot'); END;
