-- ============================================================================
-- Drive Vault (File Retriever) — Complete Supabase Setup Script
-- ============================================================================
-- Run this entire script ONCE in your Supabase Dashboard:
--   SQL Editor -> New query -> Paste this file -> Run
-- ============================================================================

create extension if not exists pgcrypto;

-- 1. User profiles (maps auth.users -> username & email)
create table if not exists public.profiles (
  id uuid primary key references auth.users(id) on delete cascade,
  username text not null unique,
  email text not null unique,
  is_admin boolean not null default false,
  created_at timestamptz not null default now()
);

-- Automatically create a profile row whenever a user signs up via Supabase Auth
create or replace function public.handle_new_user()
returns trigger
language plpgsql
security definer
set search_path = public
as $$
declare
  v_username text;
begin
  v_username := coalesce(
    nullif(trim(new.raw_user_meta_data->>'username'), ''),
    split_part(new.email, '@', 1)
  );
  insert into public.profiles (id, username, email)
  values (new.id, v_username, lower(new.email))
  on conflict (id) do nothing;
  return new;
end;
$$;

drop trigger if exists on_auth_user_created on auth.users;
create trigger on_auth_user_created
  after insert on auth.users
  for each row execute procedure public.handle_new_user();

-- Allow signing in with either username or email (safe lookup RPC)
create or replace function public.get_email_by_username(p_username text)
returns text
language sql
security definer
set search_path = public
as $$
  select email
  from public.profiles
  where lower(username) = lower(trim(p_username))
  limit 1;
$$;

grant execute on function public.get_email_by_username(text) to anon, authenticated;

-- Check username & email availability before signing up (safe boolean-only RPC)
create or replace function public.check_signup_availability(p_username text, p_email text)
returns jsonb
language sql
security definer
set search_path = public
as $$
  select jsonb_build_object(
    'username_exists', exists (
      select 1 from public.profiles where lower(username) = lower(trim(p_username))
    ),
    'email_exists', exists (
      select 1 from public.profiles where lower(email) = lower(trim(p_email))
    ) or exists (
      select 1 from auth.users where lower(email) = lower(trim(p_email))
    )
  );
$$;

grant execute on function public.check_signup_availability(text, text) to anon, authenticated;

-- 2. Folders table
create table if not exists public.folders (
  id uuid primary key default gen_random_uuid(),
  name text not null,
  normalized_name text not null unique,
  storage_account_id text,
  created_by text not null default 'System',
  created_at timestamptz not null default now(),
  uploaded_by text,
  uploaded_at timestamptz,
  modified_by text not null default 'System',
  modified_at timestamptz not null default now(),
  last_downloaded_by text,
  last_downloaded_at timestamptz,
  download_count bigint not null default 0
);

-- 3. Files table (Arabic names live in Postgres; ASCII-safe UUIDs live in Storage)
create table if not exists public.files (
  id uuid primary key default gen_random_uuid(),
  folder_id uuid not null references public.folders(id) on delete cascade,
  name text not null,
  relative_in_folder text not null,
  normalized_name text not null,
  storage_key text not null unique,
  extension text not null default '',
  size_bytes bigint not null default 0,
  sha256 text not null default '',
  created_by text not null default 'System',
  created_at timestamptz not null default now(),
  uploaded_by text,
  uploaded_at timestamptz,
  modified_by text not null default 'System',
  modified_at timestamptz not null default now(),
  last_downloaded_by text,
  last_downloaded_at timestamptz,
  download_count bigint not null default 0
);

create unique index if not exists idx_files_folder_rel_lower
  on public.files (folder_id, lower(relative_in_folder));

create index if not exists idx_files_folder_id
  on public.files (folder_id);

-- 4. Activity log (audit timeline for folders & files)
create table if not exists public.activity_log (
  id uuid primary key default gen_random_uuid(),
  target_type text not null check (target_type in ('folder', 'file')),
  target_id uuid not null,
  action text not null,
  actor text not null,
  details text not null default '',
  created_at timestamptz not null default now()
);

create index if not exists idx_activity_target
  on public.activity_log (target_type, target_id, created_at desc);

-- 5. Per-user recent searches (synced across devices)
create table if not exists public.recent_searches (
  id uuid primary key default gen_random_uuid(),
  user_id uuid not null references auth.users(id) on delete cascade,
  query text not null,
  normalized_query text not null,
  item_type text,
  relative_path text,
  searched_at timestamptz not null default now()
);

create unique index if not exists idx_recent_user_norm_query
  on public.recent_searches (user_id, normalized_query);

-- 6. Enable Row Level Security (RLS)
alter table public.profiles enable row level security;
alter table public.folders enable row level security;
alter table public.files enable row level security;
alter table public.activity_log enable row level security;
alter table public.recent_searches enable row level security;

-- Profiles policies
drop policy if exists "profiles_select_auth" on public.profiles;
create policy "profiles_select_auth" on public.profiles
  for select to authenticated using (true);

drop policy if exists "profiles_insert_own" on public.profiles;
create policy "profiles_insert_own" on public.profiles
  for insert to authenticated with check (auth.uid() = id);

drop policy if exists "profiles_update_own" on public.profiles;
create policy "profiles_update_own" on public.profiles
  for update to authenticated
  using ((select auth.uid()) = id)
  with check (
    (select auth.uid()) = id
    and is_admin = (select p.is_admin from public.profiles p where p.id = (select auth.uid()))
  );

-- Private server-only table for admin-added Google Drive accounts (Edge Function only)
create table if not exists public.storage_accounts (
  id text primary key,
  label text not null,
  client_id text not null,
  client_secret text not null,
  refresh_token text not null,
  root_folder_id text not null default '',
  added_by text not null default 'admin',
  created_at timestamptz not null default now()
);

alter table public.storage_accounts enable row level security;

-- Shared Drive Vault tables (authenticated users)
drop policy if exists "folders_all_auth" on public.folders;
create policy "folders_all_auth" on public.folders
  for all to authenticated using (true) with check (true);

drop policy if exists "files_all_auth" on public.files;
create policy "files_all_auth" on public.files
  for all to authenticated using (true) with check (true);

drop policy if exists "activity_all_auth" on public.activity_log;
create policy "activity_all_auth" on public.activity_log
  for all to authenticated using (true) with check (true);

-- Recent searches (strictly private per user)
drop policy if exists "recent_own_all" on public.recent_searches;
create policy "recent_own_all" on public.recent_searches
  for all to authenticated
  using (auth.uid() = user_id)
  with check (auth.uid() = user_id);

-- 7. Private Storage Bucket ('drive-vault') + RLS policies
insert into storage.buckets (id, name, public)
values ('drive-vault', 'drive-vault', false)
on conflict (id) do nothing;

drop policy if exists "vault_storage_select" on storage.objects;
create policy "vault_storage_select" on storage.objects
  for select to authenticated
  using (bucket_id = 'drive-vault');

drop policy if exists "vault_storage_insert" on storage.objects;
create policy "vault_storage_insert" on storage.objects
  for insert to authenticated
  with check (bucket_id = 'drive-vault');

drop policy if exists "vault_storage_update" on storage.objects;
create policy "vault_storage_update" on storage.objects
  for update to authenticated
  using (bucket_id = 'drive-vault');

drop policy if exists "vault_storage_delete" on storage.objects;
create policy "vault_storage_delete" on storage.objects
  for delete to authenticated
  using (bucket_id = 'drive-vault');
