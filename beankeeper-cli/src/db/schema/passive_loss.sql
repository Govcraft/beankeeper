CREATE TABLE IF NOT EXISTS passive_loss_setups (
    company_slug TEXT NOT NULL PRIMARY KEY REFERENCES companies(slug),
    payload TEXT NOT NULL CHECK(json_valid(payload)),
    receipt INTEGER NOT NULL UNIQUE REFERENCES audit_log(id)
) STRICT;

CREATE TABLE IF NOT EXISTS passive_loss_years (
    company_slug TEXT NOT NULL REFERENCES passive_loss_setups(company_slug),
    year INTEGER NOT NULL,
    payload TEXT NOT NULL CHECK(json_valid(payload)),
    receipt INTEGER NOT NULL UNIQUE REFERENCES audit_log(id),
    PRIMARY KEY (company_slug, year)
) STRICT;
