CREATE TABLE categorization_rules_v58 (
    id TEXT PRIMARY KEY NOT NULL,
    company_slug TEXT NOT NULL REFERENCES companies(slug),
    contains TEXT CHECK(contains IS NULL OR length(trim(contains)) > 0),
    account_code TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    supersedes TEXT CHECK(supersedes IS NULL OR supersedes != id),
    direction TEXT CHECK(direction IN ('inflow', 'outflow')),
    amount_currency TEXT,
    amount_gt INTEGER CHECK(amount_gt >= 0),
    amount_lt INTEGER CHECK(amount_lt >= 0),
    amount_eq INTEGER CHECK(amount_eq >= 0),
    counterparty_id TEXT,
    set_counterparty TEXT,
    set_project TEXT,
    CHECK((amount_currency IS NULL)
        = (amount_gt IS NULL AND amount_lt IS NULL AND amount_eq IS NULL)),
    CHECK(contains IS NOT NULL OR direction IS NOT NULL
        OR amount_currency IS NOT NULL OR counterparty_id IS NOT NULL),
    FOREIGN KEY (company_slug, account_code) REFERENCES accounts(company_slug, code)
);

INSERT INTO categorization_rules_v58 (id, company_slug, contains, account_code, priority, supersedes)
    SELECT id, company_slug, contains, account_code, priority, supersedes FROM categorization_rules;

DROP TABLE categorization_rules;
ALTER TABLE categorization_rules_v58 RENAME TO categorization_rules;
CREATE INDEX idx_rules_company_priority
    ON categorization_rules(company_slug, priority DESC, id ASC);
