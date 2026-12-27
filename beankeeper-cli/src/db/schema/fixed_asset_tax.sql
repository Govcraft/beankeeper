-- Tax facts are revised, never edited. The highest revision is current.
CREATE TABLE IF NOT EXISTS fixed_asset_tax_records (
    company_slug TEXT NOT NULL,
    asset_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    details TEXT NOT NULL CHECK(json_valid(details)),
    PRIMARY KEY(company_slug,asset_id,revision),
    FOREIGN KEY(company_slug,asset_id) REFERENCES fixed_assets(company_slug,id)
) STRICT;

-- One journal of tax depreciation. A true-up may lower earlier charges, so
-- amounts are signed. section_179 is the part of amount that is a section 179
-- deduction, and it was debited to section_179_account when one is named.
CREATE TABLE IF NOT EXISTS fixed_asset_tax_charges (
    transaction_id INTEGER PRIMARY KEY,
    company_slug TEXT NOT NULL,
    asset_id TEXT NOT NULL,
    tax_year INTEGER NOT NULL CHECK(tax_year BETWEEN 2025 AND 9999),
    date TEXT NOT NULL,
    amount INTEGER NOT NULL,
    section_179 INTEGER NOT NULL,
    section_179_account TEXT,
    CHECK(amount <> 0 OR section_179 <> 0),
    FOREIGN KEY(company_slug,transaction_id) REFERENCES transactions(company_slug,id),
    FOREIGN KEY(company_slug,asset_id) REFERENCES fixed_assets(company_slug,id),
    FOREIGN KEY(company_slug,section_179_account) REFERENCES accounts(company_slug,code)
) STRICT;

CREATE INDEX IF NOT EXISTS fixed_asset_tax_charges_asset
    ON fixed_asset_tax_charges(company_slug,asset_id,date);

CREATE TRIGGER IF NOT EXISTS fixed_asset_tax_record_no_update BEFORE UPDATE ON fixed_asset_tax_records
BEGIN SELECT RAISE(ABORT, 'fixed asset tax facts are revised, not edited'); END;

CREATE TRIGGER IF NOT EXISTS fixed_asset_tax_record_no_delete BEFORE DELETE ON fixed_asset_tax_records
BEGIN SELECT RAISE(ABORT, 'fixed asset tax facts cannot be deleted'); END;

CREATE TRIGGER IF NOT EXISTS fixed_asset_tax_charge_no_update BEFORE UPDATE ON fixed_asset_tax_charges
BEGIN SELECT RAISE(ABORT, 'fixed asset tax depreciation is immutable'); END;

CREATE TRIGGER IF NOT EXISTS fixed_asset_tax_charge_no_delete BEFORE DELETE ON fixed_asset_tax_charges
BEGIN SELECT RAISE(ABORT, 'fixed asset tax depreciation is immutable'); END;
