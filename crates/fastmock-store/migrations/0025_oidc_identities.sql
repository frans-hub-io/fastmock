create table if not exists fm_oidc_identities (
    issuer text not null,
    audience text not null,
    name text not null,
    subject text not null,
    claimed_at timestamptz not null default now(),
    primary key (issuer, audience, name)
);
create index if not exists fm_oidc_identities_name on fm_oidc_identities (name);
