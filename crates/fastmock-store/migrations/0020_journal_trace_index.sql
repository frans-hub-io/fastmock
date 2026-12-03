-- no-transaction
create index concurrently if not exists fm_journal_trace_id on fm_journal (trace_id, id desc) where trace_id is not null;
