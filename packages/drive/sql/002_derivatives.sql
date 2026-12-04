-- What Drive makes of stored files (src/derive, design S7). One result of one kind made from one stored file (a
-- version's bytes), made once: a new version is a new source, so "per version" holds by construction. The source is the
-- platform's file; its rows go with it, and the result files (tied to the source's own record) go when that record does.
create table drive_derivative (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id uuid not null,
  source uuid not null,
  kind text not null check (kind in ('text', 'thumbnail', 'preview', 'pdf', 'image', 'poster', 'web_video', 'subtitles', 'ocr')),
  spec jsonb not null default '{}',
  -- sha256 hex of kind, a newline and the canonical spec (a cover's focal point too)
  spec_digest text not null check (length(spec_digest) = 64),
  -- the maker's version: a raised one makes the result again
  tool int not null,
  state text not null default 'queued' check (state in ('queued', 'running', 'done', 'failed', 'skipped')),
  attempts int not null default 0,
  note text check (length(note) <= 500),
  -- no foreign key: a result removed elsewhere is found missing when read, and made again
  result_file uuid,
  facts jsonb not null default '{}',
  -- an image variant made for an address: evicted when unused
  on_request boolean not null default false,
  last_used_at timestamptz,
  created_at timestamptz not null default now(),
  done_at timestamptz,
  primary key (tenant_id, id),
  unique (tenant_id, source, kind, spec_digest),
  foreign key (tenant_id, source) references file_object (tenant_id, id) on delete cascade
);
create index drive_derivative_due on drive_derivative (tenant_id, state, created_at) where state in ('queued', 'skipped', 'failed');
create index drive_derivative_evict on drive_derivative (tenant_id, last_used_at) where on_request;
alter table drive_derivative enable row level security;
alter table drive_derivative force row level security;
create policy tenant_isolation on drive_derivative
  using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));

-- The words of a `text` or `ocr` result (at most 200,000 characters, as live documents' words).
create table drive_derived_text (
  tenant_id uuid not null,
  derivative uuid not null,
  words text not null,
  primary key (tenant_id, derivative),
  foreign key (tenant_id, derivative) references drive_derivative (tenant_id, id) on delete cascade
);
alter table drive_derived_text enable row level security;
alter table drive_derived_text force row level security;
create policy tenant_isolation on drive_derived_text
  using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
