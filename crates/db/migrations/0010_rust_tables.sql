-- 0010_rust_tables: the tables Rust code creates at run time, owned by
-- migrations from now on (OPS-2 S2/S5). DDL copied from the runtime
-- constants (queue::CREATE_JOBS_TABLE_SQL + the named-lease index,
-- public_tasks::CREATE_RUNS_TABLE_SQL, CREATE_EFFECT_RECEIPTS_TABLE_SQL,
-- memory CREATE_MEMORY_TABLES_SQL), each IF NOT EXISTS so the step is a
-- no-op where the tables already exist. The PostgreSQL start no longer
-- calls the runtime creators; they stay for tests and memory mode.
--
-- Row-level security (S5): rakazo_jobs carries the queue policy of
-- GRANT_JOB_QUEUE_SQL; rakazo_runs gets the policy shape of runs (system
-- bypass plus space tenant); tool_effect_receipts has no space column,
-- so it gets the system policy only; rakazo_queue_owner is read by the
-- 0011 trigger functions as the invoking login, so rakazo_app gets a
-- SELECT policy on it and nothing else (writes stay with the owner,
-- i.e. the migration role, per S4). The memory tables are TS-owned and
-- already in 0001_base with their policies; their DDL here only covers
-- a database that somehow lacks them.
--
-- The rakazo_app grants and the queue policy are (re)applied by every
-- runtime-role provision, which runs after this step (OPS-2 M2/R4); the
-- guarded block below creates them now when the group already exists
-- (adopted databases), so no window lacks the policy.

CREATE TABLE IF NOT EXISTS public.rakazo_jobs (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task text NOT NULL,
  payload jsonb NOT NULL DEFAULT '{}'::jsonb,
  queue_name text,
  run_at timestamptz NOT NULL DEFAULT now(),
  attempts int NOT NULL DEFAULT 0,
  max_attempts int NOT NULL DEFAULT 25,
  key text UNIQUE,
  priority int NOT NULL DEFAULT 0,
  locked_at timestamptz,
  locked_by text,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS rakazo_jobs_claim_idx ON public.rakazo_jobs (run_at, priority, id)
  WHERE locked_at IS NULL;
CREATE INDEX IF NOT EXISTS rakazo_jobs_named_lease_idx ON public.rakazo_jobs (queue_name, locked_at)
  WHERE queue_name IS NOT NULL AND locked_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS public.rakazo_runs (
  run_id text PRIMARY KEY,
  bot_id text NOT NULL,
  thread_id text NOT NULL,
  prompt text NOT NULL,
  model_provider text,
  model_id text,
  script jsonb,
  status text NOT NULL,
  status_history jsonb NOT NULL DEFAULT '[]'::jsonb,
  fence bigint NOT NULL DEFAULT 0,
  events jsonb NOT NULL DEFAULT '[]'::jsonb,
  checkpoint jsonb,
  messaging_mirrored_at timestamptz,
  task_id text,
  trigger text,
  space_id text,
  user_id text,
  created_at timestamptz,
  updated_at timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE public.rakazo_runs
  ADD COLUMN IF NOT EXISTS checkpoint jsonb,
  ADD COLUMN IF NOT EXISTS messaging_mirrored_at timestamptz,
  ADD COLUMN IF NOT EXISTS task_id text,
  ADD COLUMN IF NOT EXISTS trigger text,
  ADD COLUMN IF NOT EXISTS space_id text,
  ADD COLUMN IF NOT EXISTS user_id text,
  ADD COLUMN IF NOT EXISTS created_at timestamptz;
CREATE INDEX IF NOT EXISTS rakazo_runs_task_id_idx ON public.rakazo_runs (task_id)
  WHERE task_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS rakazo_runs_working_idx ON public.rakazo_runs (run_id)
  WHERE status IN ('queued', 'leased', 'running');
CREATE INDEX IF NOT EXISTS rakazo_runs_queued_conversation_idx
  ON public.rakazo_runs (thread_id, bot_id, space_id, user_id)
  WHERE status = 'queued' AND trigger IN ('user', 'reaction');

CREATE TABLE IF NOT EXISTS public.tool_effect_receipts (
  run_id text NOT NULL,
  effect_key text NOT NULL,
  result jsonb NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (run_id, effect_key)
);

CREATE TABLE IF NOT EXISTS public.memory_documents (
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text,
  "spaceId" text NOT NULL,
  "userId" text NOT NULL,
  "botId" text,
  scope text NOT NULL,
  path text NOT NULL,
  content text NOT NULL DEFAULT '',
  revision int NOT NULL DEFAULT 1,
  "createdAt" timestamptz NOT NULL DEFAULT now(),
  "updatedAt" timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT memory_documents_space_scope_bot_path_key UNIQUE ("spaceId", scope, "botId", path)
);
CREATE TABLE IF NOT EXISTS public.memory_revisions (
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text,
  "documentId" text NOT NULL REFERENCES public.memory_documents(id) ON DELETE CASCADE,
  revision int NOT NULL,
  content text NOT NULL,
  "sourceRunId" text,
  "sourceThreadId" text,
  "createdAt" timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT memory_revisions_document_revision_key UNIQUE ("documentId", revision)
);
CREATE TABLE IF NOT EXISTS public.member_memory_documents (
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text,
  "spaceId" text NOT NULL,
  "botId" text NOT NULL,
  "memberUserId" text NOT NULL,
  path text NOT NULL,
  content text NOT NULL DEFAULT '',
  revision int NOT NULL DEFAULT 1,
  "createdAt" timestamptz NOT NULL DEFAULT now(),
  "updatedAt" timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT member_memory_documents_space_bot_member_path_key
    UNIQUE ("spaceId", "botId", "memberUserId", path)
);
CREATE TABLE IF NOT EXISTS public.member_memory_revisions (
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text,
  "documentId" text NOT NULL REFERENCES public.member_memory_documents(id) ON DELETE CASCADE,
  revision int NOT NULL,
  content text NOT NULL,
  "sourceRunId" text,
  "sourceThreadId" text,
  "createdAt" timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS member_memory_revisions_document_revision_idx
  ON public.member_memory_revisions ("documentId", revision);

-- One-row owner switch for the queue triggers (S4). OPS-21 flips it.
CREATE TABLE IF NOT EXISTS public.rakazo_queue_owner (
  owner text NOT NULL CHECK (owner IN ('rust', 'typescript'))
);
INSERT INTO public.rakazo_queue_owner (owner)
SELECT 'rust' WHERE NOT EXISTS (SELECT 1 FROM public.rakazo_queue_owner);

-- Row-level security (S5). Policies are dropped and recreated so a
-- re-applied step converges; ENABLE ROW LEVEL SECURITY is idempotent.
-- Statements naming the rakazo_app group sit in the guarded block at
-- the end: on a fresh database the group is created only by the
-- runtime-role provision that runs after this step (M2), and that
-- provision applies the same queue policy and grants (R4).
ALTER TABLE public.rakazo_jobs ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.rakazo_runs ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS rakazo_runs_system ON public.rakazo_runs;
CREATE POLICY rakazo_runs_system ON public.rakazo_runs
  USING ((SELECT public.app_rls_bypass() AS app_rls_bypass));
DROP POLICY IF EXISTS rakazo_runs_tenant ON public.rakazo_runs;
CREATE POLICY rakazo_runs_tenant ON public.rakazo_runs
  USING (("space_id" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));

ALTER TABLE public.tool_effect_receipts ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS tool_effect_receipts_system ON public.tool_effect_receipts;
CREATE POLICY tool_effect_receipts_system ON public.tool_effect_receipts
  USING ((SELECT public.app_rls_bypass() AS app_rls_bypass));

ALTER TABLE public.rakazo_queue_owner ENABLE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS rakazo_queue_owner_system ON public.rakazo_queue_owner;
CREATE POLICY rakazo_queue_owner_system ON public.rakazo_queue_owner
  USING ((SELECT public.app_rls_bypass() AS app_rls_bypass));

-- Group-scoped queue policy, trigger read access and queue grants,
-- only when the group already exists (adopted databases); the
-- runtime-role provision applies the same policy and grants on a
-- fresh database right after this step.
DO $queue$
BEGIN
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rakazo_app') THEN
    EXECUTE 'DROP POLICY IF EXISTS rakazo_app_queue ON public.rakazo_jobs';
    EXECUTE 'CREATE POLICY rakazo_app_queue ON public.rakazo_jobs '
         || 'FOR ALL TO rakazo_app USING (true) WITH CHECK (true)';
    EXECUTE 'DROP POLICY IF EXISTS rakazo_queue_owner_read ON public.rakazo_queue_owner';
    EXECUTE 'CREATE POLICY rakazo_queue_owner_read ON public.rakazo_queue_owner '
         || 'FOR SELECT TO rakazo_app USING (true)';
    EXECUTE 'GRANT SELECT, INSERT, UPDATE, DELETE ON public.rakazo_jobs TO rakazo_app';
    EXECUTE 'GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO rakazo_app';
  END IF;
END
$queue$;
