-- Run this small update in Supabase SQL Editor if you already ran setup.sql earlier.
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
