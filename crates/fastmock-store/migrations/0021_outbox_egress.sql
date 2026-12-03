alter table fm_outbox add column if not exists templated_host boolean not null default false;
alter table fm_outbox add column if not exists hops integer not null default 0;
