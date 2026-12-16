-- TS-base: 20270130000000_plugin_submission_actions
-- TS-fingerprint: c0ffacf84683237af2d45f5881ef41ca667701270b03d450f6c5884b49f67b00
-- TS-counts: tables=183 policies=211 triggers=32 functions=32 foreign_keys=301
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rakazo_app') THEN
        BEGIN
            CREATE ROLE rakazo_app NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE;
        EXCEPTION WHEN insufficient_privilege THEN
            RAISE EXCEPTION 'Could not create role rakazo_app; the migration role needs CREATEROLE, or create it NOLOGIN NOBYPASSRLS yourself';
        END;
    END IF;
END $$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;

SET check_function_bodies = false;

--
--




--
--



--
--



--
--

CREATE SCHEMA rakazo_private;


--
--

CREATE TYPE public."RoutineItemDecision" AS ENUM (
    'reported',
    'skipped'
);


--
--

CREATE FUNCTION public.app_manage_organization_item(organization_id text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT public.app_organization_item(organization_id) AND EXISTS (
      SELECT 1 FROM public."member" m
      WHERE m."organizationId" = organization_id
        AND m."userId" = NULLIF(current_setting('app.user_id', true), '')
        AND EXISTS (
          SELECT 1 FROM unnest(string_to_array(m."role", ',')) AS role
          WHERE trim(role) IN ('owner', 'admin')
        )
    )
  $$;


--
--

CREATE FUNCTION public.app_organization_item(organization_id text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT EXISTS (
      SELECT 1 FROM public."spaces" s
      JOIN public."member" m ON m."organizationId" = s."organizationId"
      WHERE s."id" = NULLIF(current_setting('app.space_id', true), '')
        AND s."organizationId" = organization_id
        AND m."userId" = NULLIF(current_setting('app.user_id', true), '')
        AND m."role" <> 'guest'
    )
  $$;


--
--

CREATE FUNCTION public.app_rls_bypass() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT coalesce(current_setting('app.rls_bypass', true) = 'on', false) AND (
      NOT EXISTS (SELECT 1 FROM rakazo_private.rls_bypass_keys)
      OR EXISTS (
        SELECT 1 FROM rakazo_private.rls_bypass_keys
        WHERE digest = sha256(convert_to(coalesce(current_setting('app.rls_bypass_key', true), ''), 'UTF8'))
      )
    )
  $$;


--
--

CREATE FUNCTION public.app_vault_item_unrestricted(credential_id text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT NOT EXISTS (
      SELECT 1 FROM public.vault_credential_limits
      WHERE "credentialId" = credential_id
        AND (public.app_rls_bypass()
          OR "userId" = NULLIF(current_setting('app.user_id', true), ''))
    )
  $$;


--
--

CREATE FUNCTION public.app_vault_run_unrestricted(owner_id text, space_id text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT (public.app_rls_bypass()
      OR (owner_id = NULLIF(current_setting('app.user_id', true), '')
        AND space_id = NULLIF(current_setting('app.space_id', true), '')))
    AND NOT EXISTS (
      SELECT 1 FROM public.vault_credentials v
      WHERE v."userId" = owner_id AND (v."spaceId" IS NULL OR v."spaceId" = space_id)
        AND (v."policy" <> 'allow' OR NOT public.app_vault_item_unrestricted(v.id))
    )
  $$;


--
--

CREATE FUNCTION public.audit_events_append_only() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    RAISE EXCEPTION 'audit_events is append-only';
END;
$$;


--
--

CREATE FUNCTION public.billing_audit_account_closed() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
BEGIN
 INSERT INTO public.billing_audit_events(source,kind,"organizationId",details)
 VALUES ('closed:'||gen_random_uuid()::text,'account_closed',OLD."organizationId",to_jsonb(OLD));
 RETURN OLD;
END $$;


--
--

CREATE FUNCTION public.billing_audit_credit() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE delta BIGINT; event_kind TEXT;
BEGIN
 delta := NEW."amountMicros" - CASE WHEN TG_OP='INSERT' THEN 0 ELSE OLD."amountMicros" END;
 event_kind := CASE
  WHEN TG_OP='INSERT' AND NEW.pending THEN 'reservation'
  WHEN TG_OP='INSERT' AND NEW.source LIKE 'grant:%' THEN 'grant'
  WHEN TG_OP='INSERT' THEN 'purchase'
  WHEN OLD.pending AND NOT NEW.pending THEN 'settlement'
  WHEN NEW.source LIKE 'purchase:%' AND delta < 0 THEN 'refund'
  WHEN delta <> 0 THEN 'correction'
  WHEN NEW.usage IS DISTINCT FROM OLD.usage THEN 'receipt'
  WHEN NEW."providerRequestId" IS DISTINCT FROM OLD."providerRequestId" THEN 'provider_request'
  ELSE 'reconciliation' END;
 INSERT INTO public.billing_audit_events(source,kind,"organizationId","callId","userId","spaceId",provider,model,"providerRequestId","amountMicros",details)
 VALUES ('credit:'||NEW.id||':'||NEW."auditRevision",event_kind,NEW."organizationId",NEW."callId",NEW."userId",NEW."spaceId",NEW.provider,NEW.model,NEW."providerRequestId",delta,
 jsonb_build_object('entry',to_jsonb(NEW),'previous',CASE WHEN TG_OP='INSERT' THEN NULL ELSE to_jsonb(OLD) END));
 RETURN NEW;
END $$;


--
--

CREATE FUNCTION public.billing_audit_immutable() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN RAISE EXCEPTION 'Billing audit events are append-only'; END $$;


--
--

CREATE FUNCTION public.billing_audit_lot() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
BEGIN
 INSERT INTO public.billing_audit_events(source,kind,"organizationId",details)
 VALUES ('lot:'||NEW.id||':'||NEW."auditRevision", CASE WHEN TG_OP='UPDATE' AND NEW."expiredMicros">OLD."expiredMicros" THEN 'credits_expired' ELSE 'credit_allocation' END, NEW."organizationId",to_jsonb(NEW));
 RETURN NEW;
END $$;


--
--

CREATE FUNCTION public.billing_audit_revision() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN NEW."auditRevision" := OLD."auditRevision" + 1; RETURN NEW; END $$;


--
--

CREATE FUNCTION public.billing_audit_usage() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE org TEXT;
BEGIN
 SELECT "organizationId" INTO org FROM public.model_credit_entries WHERE "callId"=NEW."callId";
 IF org IS NULL THEN SELECT "organizationId" INTO org FROM public.spaces WHERE id=NEW."spaceId"; END IF;
 INSERT INTO public.billing_audit_events(source,kind,"organizationId","callId","userId","spaceId",provider,model,"providerRequestId",details)
 VALUES ('usage:'||NEW.id||':'||NEW."auditRevision",CASE WHEN TG_OP='INSERT' THEN 'usage' ELSE 'usage_correction' END,org,NEW."callId",NEW."userId",NEW."spaceId",NEW.provider,NEW.model,NEW."providerRequestId",to_jsonb(NEW));
 RETURN NEW;
END $$;


--
--

CREATE FUNCTION public.billing_credit_identity_immutable() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
 IF NEW."organizationId" IS DISTINCT FROM OLD."organizationId" OR NEW."callId" IS DISTINCT FROM OLD."callId"
 OR NEW."userId" IS DISTINCT FROM OLD."userId" OR NEW."spaceId" IS DISTINCT FROM OLD."spaceId"
 OR NEW.provider IS DISTINCT FROM OLD.provider OR NEW.model IS DISTINCT FROM OLD.model OR NEW.source IS DISTINCT FROM OLD.source
 OR (OLD."providerRequestId" IS NOT NULL AND NEW."providerRequestId" IS DISTINCT FROM OLD."providerRequestId")
 THEN RAISE EXCEPTION 'Credit attribution is immutable'; END IF;
 RETURN NEW;
END $$;


--
--

CREATE FUNCTION public.clear_routine_computer_on_device_change() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'public', 'pg_temp'
    AS $$
DECLARE
  affected_owner text;
BEGIN
  affected_owner := COALESCE(NEW."userId", OLD."userId");
  IF TG_OP = 'UPDATE' AND OLD."kind" = 'computer' AND OLD."revokedAt" IS NULL THEN
    affected_owner := OLD."userId";
  END IF;
  PERFORM pg_advisory_xact_lock(hashtext('routine_computer'), hashtext(affected_owner));
  UPDATE routines SET "computerPromptHash" = NULL
  WHERE "userId" = affected_owner AND "computerPromptHash" IS NOT NULL;
  RETURN NULL;
END;
$$;


--
--

CREATE FUNCTION public.clear_routine_computer_prompt_hash() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF NEW."computerPromptHash" IS NOT NULL
     AND NEW."computerPromptHash" IS NOT DISTINCT FROM OLD."computerPromptHash"
     AND (NEW.prompt IS DISTINCT FROM OLD.prompt
       OR NEW.name IS DISTINCT FROM OLD.name
       OR NEW."userId" IS DISTINCT FROM OLD."userId"
       OR NEW."botId" IS DISTINCT FROM OLD."botId"
       OR NEW."inChat"
       OR NEW.watch IS NOT NULL) THEN
    NEW."computerPromptHash" := NULL;
  END IF;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.clear_routine_failure_paused() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  NEW."failurePaused" := false;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.clear_routine_items_on_transfer() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM "routine_items" WHERE "routineId" = OLD.id AND "spaceId" = OLD."spaceId";
    NEW."rememberItems" := false;
    RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.deployment_settings_host_enabled_at() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF TG_OP = 'INSERT' THEN
    IF NEW."computerHost" = 'this-mac' THEN
      NEW."computerHostEnabledAt" := CURRENT_TIMESTAMP;
    ELSE
      NEW."computerHostEnabledAt" := NULL;
    END IF;
  ELSIF NEW."computerHost" IS DISTINCT FROM OLD."computerHost" THEN
    IF NEW."computerHost" = 'this-mac' THEN
      NEW."computerHostEnabledAt" := CURRENT_TIMESTAMP;
    ELSE
      NEW."computerHostEnabledAt" := NULL;
    END IF;
  ELSE
    NEW."computerHostEnabledAt" := OLD."computerHostEnabledAt";
  END IF;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.ensure_default_space_membership() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  INSERT INTO "space_members" (
    "id", "spaceId", "organizationId", "userId", "role", "createdAt"
  )
  SELECT
    'default-space-member:' || NEW."id",
    space."id",
    NEW."organizationId",
    NEW."userId",
    NEW."role",
    NEW."createdAt"
  FROM "spaces" AS space
  WHERE space."organizationId" = NEW."organizationId"
    AND space."isDefault"
  ON CONFLICT ("spaceId", "userId") DO NOTHING;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.refuse_runs_in_paused_space() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM "spaces" WHERE "id" = NEW."spaceId" AND "pausedAt" IS NOT NULL) THEN
    RAISE EXCEPTION 'This space is paused' USING ERRCODE = 'RKZ01';
  END IF;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.revoke_bot_screens() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF NEW."computerId" IS DISTINCT FROM OLD."computerId" OR NEW."archivedAt" IS DISTINCT FROM OLD."archivedAt" THEN
    NEW."screenGeneration" := OLD."screenGeneration" + 1;
  END IF;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.revoke_computer_screens() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF NEW.kind IS DISTINCT FROM OLD.kind
    OR NEW."providerRef" IS DISTINCT FROM OLD."providerRef"
    OR (
      NEW.state IS DISTINCT FROM OLD.state
      AND NOT (OLD.state = 'booting' AND NEW.state = 'running')
      AND NOT (
        OLD.state IN ('running', 'suspending')
        AND NEW.state IN ('running', 'suspending')
      )
    ) THEN
    NEW."screenGeneration" := OLD."screenGeneration" + 1;
  END IF;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.schedule_departed_calendar_disconnect() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
  connection_id TEXT;
BEGIN
  UPDATE meeting_calendar_connections
    SET disconnecting = true
    WHERE "spaceId" = OLD."spaceId" AND "userId" = OLD."userId" AND NOT disconnecting
    RETURNING id INTO connection_id;

  IF connection_id IS NOT NULL AND to_regnamespace('graphile_worker') IS NOT NULL THEN
    PERFORM graphile_worker.add_job(
      'meeting.calendar-sync',
      json_build_object('connectionId', connection_id),
      queue_name => 'meeting-calendar:' || connection_id,
      run_at => now() + interval '65 seconds',
      job_key => 'meeting-calendar:disconnect:' || connection_id
    );
  END IF;
  RETURN OLD;
END;
$$;


--
--

CREATE FUNCTION public.schedule_run_reply_delivery() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF to_regnamespace('graphile_worker') IS NOT NULL THEN
    PERFORM graphile_worker.add_job(
      'messaging.reply',
      json_build_object('runId', NEW.id),
      run_at => CASE WHEN NEW.status = 'cancelled' THEN now() ELSE now() + interval '90 seconds' END,
      job_key => 'messaging.reply:' || NEW.id
    );
  END IF;
  RETURN NEW;
END;
$$;


--
--

CREATE FUNCTION public.security_events_append_only() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    RAISE EXCEPTION 'security_events is append-only';
END;
$$;


--
--

CREATE FUNCTION public.shred_space_keys() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  DELETE FROM "space_keys" WHERE "spaceId" IN (OLD.id, 'vault:' || OLD.id);
  RETURN OLD;
END;
$$;


--
--

CREATE FUNCTION public.shred_user_vault_keys() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  DELETE FROM "space_keys" WHERE "spaceId" = 'user:' || OLD.id;
  RETURN OLD;
END;
$$;


--
--

CREATE FUNCTION public.signal_bot_computer_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  IF OLD."computerId" IS NOT NULL THEN
    PERFORM signal_lease_topic('computer-lease:' || OLD."computerId");
  END IF;
  RETURN NULL;
END;
$$;


--
--

CREATE FUNCTION public.signal_computer_lease_released() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  PERFORM signal_lease_topic('computer-lease:' || OLD."computerId");
  RETURN NULL;
END;
$$;


--
--

CREATE FUNCTION public.signal_computer_maintenance_end() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
  PERFORM signal_lease_topic('computer-lease:' || OLD.id);
  RETURN NULL;
END;
$$;


--
--

CREATE FUNCTION public.signal_lease_topic(topic text) RETURNS void
    LANGUAGE sql
    AS $$
  SELECT pg_notify('rakazo_events', json_build_object('topic', topic, 'payload', '')::text);
$$;


--
--

CREATE FUNCTION public.signal_run_lease_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
  bot_computer text;
BEGIN
  PERFORM signal_lease_topic('run-lease:' || OLD.id);
  IF OLD.status = 'running' AND OLD."computerUseStartedAt" IS NOT NULL
     AND (TG_OP = 'DELETE' OR NEW.status IS DISTINCT FROM 'running') THEN
    SELECT "computerId" INTO bot_computer FROM bots WHERE id = OLD."botId";
    IF bot_computer IS NOT NULL THEN
      PERFORM signal_lease_topic('computer-lease:' || bot_computer);
    END IF;
  END IF;
  RETURN NULL;
END;
$$;




--
--

CREATE TABLE public.access_grants (
    id text NOT NULL,
    email text NOT NULL,
    "creditCents" integer DEFAULT 0 NOT NULL,
    "freeMonths" integer DEFAULT 0 NOT NULL,
    "createdById" text,
    "organizationId" text,
    "appliedAt" timestamp(3) without time zone,
    "revokedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    code text,
    "byokTier" text
);


--
--

CREATE TABLE public.account (
    id text NOT NULL,
    "accountId" text NOT NULL,
    "providerId" text NOT NULL,
    "userId" text NOT NULL,
    "accessToken" text,
    "refreshToken" text,
    "idToken" text,
    "accessTokenExpiresAt" timestamp(3) without time zone,
    "refreshTokenExpiresAt" timestamp(3) without time zone,
    scope text,
    password text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.action_approval_rules (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "action_approval_rules_workspaceId_not_null" NOT NULL,
    "createdByUserId" text NOT NULL,
    effect text NOT NULL,
    "matchKind" text NOT NULL,
    "matchValue" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.action_auto_review_preferences (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "action_auto_review_preferences_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "skipApprovals" boolean DEFAULT false NOT NULL
);


--
--

CREATE TABLE public.agent_connections (
    id text NOT NULL,
    "requesterBotId" text NOT NULL,
    "targetBotId" text NOT NULL,
    status text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "requestVersion" integer DEFAULT 1 NOT NULL
);


--
--

CREATE TABLE public.agent_homes (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "agent_homes_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    revision text DEFAULT 'empty'::text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.agent_imports (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL,
    source text NOT NULL,
    created jsonb NOT NULL,
    "importKey" text,
    "requestDigest" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.agent_secrets (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "createdByUserId" text NOT NULL,
    name text NOT NULL,
    "secretId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    CONSTRAINT agent_secrets_name_check CHECK ((name ~ '^[A-Z_][A-Z0-9_]{0,63}$'::text))
);


--
--

CREATE TABLE public.agent_skill_spaces (
    "skillId" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL
);


--
--

CREATE TABLE public.agent_skills (
    id text NOT NULL,
    "spaceId" text,
    "userId" text,
    name text NOT NULL,
    description text NOT NULL,
    content text NOT NULL,
    source text DEFAULT 'user'::text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "installId" text,
    files jsonb,
    "allSpaces" boolean DEFAULT false NOT NULL,
    "organizationId" text,
    CONSTRAINT agent_skills_ownership_check CHECK (((("organizationId" IS NULL) AND ("spaceId" IS NOT NULL) AND ("userId" IS NOT NULL)) OR (("organizationId" IS NOT NULL) AND ("spaceId" IS NULL) AND ("userId" IS NULL))))
);


--
--

CREATE TABLE public.ai_data_consents (
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "recipientKey" text NOT NULL,
    version text NOT NULL,
    "grantedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.ai_data_declines (
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "recipientKey" text NOT NULL,
    version text NOT NULL,
    "declinedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.api_keys (
    id text NOT NULL,
    "configId" text DEFAULT 'default'::text NOT NULL,
    name text,
    start text,
    "referenceId" text NOT NULL,
    prefix text,
    key text NOT NULL,
    "refillInterval" integer,
    "refillAmount" integer,
    "lastRefillAt" timestamp(3) without time zone,
    enabled boolean DEFAULT true,
    "rateLimitEnabled" boolean DEFAULT true,
    "rateLimitTimeWindow" integer,
    "rateLimitMax" integer,
    "requestCount" integer DEFAULT 0,
    remaining integer,
    "lastRequest" timestamp(3) without time zone,
    "expiresAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    permissions text,
    metadata text
);


--
--

CREATE TABLE public.artifacts (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "artifacts_workspaceId_not_null" NOT NULL,
    "botId" text,
    "userId" text NOT NULL,
    "runId" text,
    name text NOT NULL,
    "mimeType" text NOT NULL,
    size integer NOT NULL,
    hash text NOT NULL,
    "storageKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "groupId" text,
    description text,
    "rootArtifactId" text,
    version integer DEFAULT 1 NOT NULL,
    "clientNonce" text,
    standalone boolean DEFAULT false NOT NULL,
    "meetingSessionId" text,
    "memberUserId" text
);


--
--

CREATE TABLE public.attempts (
    id text NOT NULL,
    "runId" text NOT NULL,
    fence integer NOT NULL,
    status text NOT NULL,
    error text,
    "startedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "finishedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.audit_event_forwarding (
    id text DEFAULT 'default'::text NOT NULL,
    "lastCreatedAt" timestamp(3) without time zone,
    "lastEventId" text,
    failures integer DEFAULT 0 NOT NULL,
    "nextAttemptAt" timestamp(3) without time zone,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.audit_events (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    "spaceId" text,
    "spaceName" text,
    "actorType" text NOT NULL,
    "actorId" text,
    "actorLabel" text,
    action text NOT NULL,
    "targetType" text,
    "targetId" text,
    "targetLabel" text,
    outcome text NOT NULL,
    "runId" text,
    "threadId" text,
    ip text,
    "userAgent" text,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.billing_accounts (
    "organizationId" text NOT NULL,
    "customerId" text NOT NULL,
    "subscriptionId" text,
    "subscriptionItemId" text,
    "priceId" text,
    status text,
    seats integer,
    "trialEndsAt" timestamp(3) without time zone,
    "currentPeriodEndsAt" timestamp(3) without time zone,
    "cancelAtPeriodEnd" boolean DEFAULT false NOT NULL,
    "endedAt" timestamp(3) without time zone,
    "subscribedAt" timestamp(3) without time zone,
    "syncedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "creditAmountCents" integer,
    "byokPriceCents" integer,
    "cancellationReason" text,
    "cancellationComment" text,
    "currentPeriodStartsAt" timestamp(3) without time zone,
    "byokInterval" text,
    "paidAt" timestamp(3) without time zone,
    "byokTier" text
);


--
--

CREATE TABLE public.billing_audit_events (
    id text DEFAULT (gen_random_uuid())::text NOT NULL,
    source text NOT NULL,
    kind text NOT NULL,
    "organizationId" text,
    "callId" text,
    "userId" text,
    "spaceId" text,
    provider text,
    model text,
    "providerRequestId" text,
    "amountMicros" bigint DEFAULT 0 NOT NULL,
    currency text DEFAULT 'usd'::text NOT NULL,
    details jsonb NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.boards (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    name text DEFAULT 'Board'::text NOT NULL,
    "ticketPrefix" text DEFAULT 'RAK'::text NOT NULL,
    "nextNumber" integer DEFAULT 1 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.bot_deletions (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "bot_deletions_workspaceId_not_null" NOT NULL,
    name text NOT NULL,
    "deletedByUserId" text NOT NULL,
    "memoriesPreserved" boolean NOT NULL,
    "deletedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.bot_email_addresses (
    name text NOT NULL,
    "botId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "unverifiedNoticeAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.bot_email_message_labels (
    "messageId" text NOT NULL,
    "labelId" text NOT NULL,
    "runId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.bot_email_messages (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    key text NOT NULL,
    "messageId" text,
    "references" text[],
    "fromAddress" text NOT NULL,
    "fromName" text NOT NULL,
    verified boolean NOT NULL,
    sent boolean DEFAULT false NOT NULL,
    "to" text[],
    cc text[],
    subject text NOT NULL,
    text text NOT NULL,
    attachments jsonb DEFAULT '[]'::jsonb NOT NULL,
    "receivedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "searchTokens" integer[],
    "threadId" text,
    "readAt" timestamp(3) without time zone,
    "archivedAt" timestamp(3) without time zone,
    "handledRunId" text
);


--
--

CREATE TABLE public.bot_email_sends (
    id text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL,
    "sentAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "recipientCount" integer DEFAULT 10 NOT NULL,
    CONSTRAINT "bot_email_sends_recipientCount_check" CHECK ((("recipientCount" >= 1) AND ("recipientCount" <= 10)))
);


--
--

CREATE TABLE public.bot_mcp_servers (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "bot_mcp_servers_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "serverId" text NOT NULL,
    "userId" text NOT NULL,
    "allowAllTools" boolean DEFAULT true NOT NULL,
    "allowedTools" jsonb DEFAULT '[]'::jsonb NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.bot_secrets (
    id text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    name text NOT NULL,
    origin text NOT NULL,
    auth jsonb NOT NULL,
    ciphertext text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.bot_sections (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "bot_sections_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    name text NOT NULL,
    "position" integer DEFAULT 0 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.bot_template_shares (
    id text NOT NULL,
    "templateId" text NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    template jsonb NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    reason text,
    version integer,
    "reviewedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.bots (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "bots_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    name text NOT NULL,
    description text DEFAULT ''::text NOT NULL,
    instructions text DEFAULT ''::text NOT NULL,
    color text NOT NULL,
    "notifyOnFinish" boolean DEFAULT true NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "parentBotId" text,
    pinned boolean DEFAULT false NOT NULL,
    "archivedAt" timestamp(3) without time zone,
    "spawnKey" text,
    "computerId" text,
    "computerSwitching" boolean DEFAULT false NOT NULL,
    "voiceId" text,
    "autoSpeak" boolean DEFAULT false NOT NULL,
    "sectionId" text,
    "memoryScope" text,
    "modelProvider" text,
    "modelId" text,
    "thinkingLevel" text,
    "webhookSecretId" text,
    "position" integer DEFAULT 0 NOT NULL,
    "teamChatAmbientEnabled" boolean DEFAULT false NOT NULL,
    "teamChatRules" text DEFAULT ''::text NOT NULL,
    "screenGeneration" integer DEFAULT 0 NOT NULL,
    "disabledBuiltinTools" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "instructionHistory" jsonb DEFAULT '[]'::jsonb NOT NULL,
    "fleetManagement" boolean DEFAULT true NOT NULL,
    "crossSpaceCommunication" boolean DEFAULT true NOT NULL,
    "avatarSet" text DEFAULT 'organic'::text NOT NULL,
    "dailyCheckIns" boolean DEFAULT true NOT NULL,
    "avatarSetPinned" boolean DEFAULT false NOT NULL,
    "replyMode" text DEFAULT 'chat'::text NOT NULL,
    "modelCredentialId" text,
    "conversationMode" text DEFAULT 'shared'::text NOT NULL,
    "browserEgress" jsonb,
    CONSTRAINT bots_conversation_mode_chk CHECK (("conversationMode" = ANY (ARRAY['shared'::text, 'private'::text]))),
    CONSTRAINT "bots_memoryScope_check" CHECK ((("memoryScope" IS NULL) OR ("memoryScope" = ANY (ARRAY['isolated'::text, 'shared'::text]))))
);


--
--

CREATE TABLE public.browser_profiles (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "browser_profiles_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    "secretId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.call_push_devices (
    id text NOT NULL,
    "expoTokenDigest" text,
    "voipTokenDigest" text,
    "userId" text NOT NULL,
    "sessionId" text NOT NULL,
    ciphertext text NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.capability_install_spaces (
    "installId" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL
);


--
--

CREATE TABLE public.capability_installs (
    id text NOT NULL,
    "spaceId" text,
    "userId" text,
    kind text NOT NULL,
    name text NOT NULL,
    source text NOT NULL,
    version text,
    digest text,
    config jsonb DEFAULT '{}'::jsonb NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "secretId" text,
    "allSpaces" boolean DEFAULT false NOT NULL,
    "organizationId" text,
    CONSTRAINT capability_installs_ownership_check CHECK (((("organizationId" IS NULL) AND ("spaceId" IS NOT NULL) AND ("userId" IS NOT NULL)) OR (("organizationId" IS NOT NULL) AND ("spaceId" IS NULL) AND ("userId" IS NULL))))
);


--
--

CREATE TABLE public.chat_group_members (
    id text NOT NULL,
    "groupId" text NOT NULL,
    "botId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.chat_groups (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "chat_groups_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    name text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    pinned boolean DEFAULT false NOT NULL,
    "sectionId" text,
    "archivedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.cloud_agents (
    id text NOT NULL,
    "operationKey" text NOT NULL,
    "providerKey" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    "messageId" text,
    "remoteId" text,
    "latestRunId" text,
    title text NOT NULL,
    status text DEFAULT 'running'::text NOT NULL,
    url text DEFAULT ''::text NOT NULL,
    branch text,
    "prUrl" text,
    "launchRequest" jsonb NOT NULL,
    "launchDispatched" boolean DEFAULT false NOT NULL,
    followup jsonb,
    "cancelRequested" boolean DEFAULT false NOT NULL,
    generation integer DEFAULT 0 NOT NULL,
    "wakeGeneration" integer DEFAULT '-1'::integer NOT NULL,
    version integer DEFAULT 0 NOT NULL,
    "nextPollAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP,
    "errorCount" integer DEFAULT 0 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "followupDispatchedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.collection_record_activities (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "recordId" text NOT NULL,
    "memberUserId" text,
    kind text NOT NULL,
    "sourceId" text NOT NULL,
    "occurredAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.collection_record_keys (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "collectionId" text NOT NULL,
    "recordId" text NOT NULL,
    kind text NOT NULL,
    value text NOT NULL
);


--
--

CREATE TABLE public.collection_record_relations (
    "spaceId" text NOT NULL,
    "fromRecordId" text NOT NULL,
    "fieldId" text NOT NULL,
    "toRecordId" text NOT NULL
);


--
--

CREATE TABLE public.collection_records (
    id text NOT NULL,
    "collectionId" text NOT NULL,
    "spaceId" text NOT NULL,
    "values" jsonb NOT NULL,
    "startsAt" timestamp(3) without time zone,
    "endsAt" timestamp(3) without time zone,
    "allDay" boolean DEFAULT false NOT NULL,
    "searchTokens" integer[] DEFAULT ARRAY[]::integer[],
    "createdByBotId" text,
    "createdByUserId" text,
    "archivedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.collections (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    name text NOT NULL,
    icon text,
    "iconColor" text,
    "createdByBotId" text,
    "createdByUserId" text,
    "memberUserId" text,
    kind text,
    fields jsonb NOT NULL,
    views jsonb NOT NULL,
    "archivedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.computer_allowance_grants (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    "amountCents" integer NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.computer_execution_leases (
    id text NOT NULL,
    "computerId" text NOT NULL,
    "botId" text NOT NULL,
    "runId" text NOT NULL,
    fence integer DEFAULT 0 NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.computer_home_versions (
    id text NOT NULL,
    "computerId" text NOT NULL,
    "storageId" text NOT NULL,
    revision text NOT NULL,
    "savedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.computer_runs (
    id text NOT NULL,
    "computerId" text NOT NULL,
    "spaceId" text,
    "userId" text,
    kind text NOT NULL,
    "startedAt" timestamp(3) without time zone NOT NULL,
    "endedAt" timestamp(3) without time zone,
    "endReason" text,
    "providerRef" text,
    "lastSeenAt" timestamp(3) without time zone,
    size text,
    "ownConnection" boolean DEFAULT false NOT NULL
);


--
--

CREATE TABLE public.computer_updates (
    id text NOT NULL,
    "computerId" text NOT NULL,
    "botId" text NOT NULL,
    action text DEFAULT 'update'::text NOT NULL,
    status text DEFAULT 'queued'::text NOT NULL,
    stage text DEFAULT 'preparing'::text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.computers (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "computers_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    kind text NOT NULL,
    "providerRef" text,
    state text DEFAULT 'stopped'::text NOT NULL,
    "controlHolder" text DEFAULT 'none'::text NOT NULL,
    "controlLeaseId" text,
    "controlFence" integer DEFAULT 0 NOT NULL,
    "screenUrl" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "controlLeaseExpiresAt" timestamp(3) without time zone,
    scope text DEFAULT 'team'::text NOT NULL,
    "scopeKey" text NOT NULL,
    "homeKey" text NOT NULL,
    "homeRevision" text DEFAULT 'empty'::text NOT NULL,
    "controlBotId" text,
    "maintenanceId" text,
    "screenGeneration" integer DEFAULT 0 NOT NULL,
    "runningSince" timestamp(3) without time zone,
    "homeStorageId" text,
    "homeStorageKey" text,
    "homeStorageRevision" text,
    "homeRevisionAt" timestamp(3) without time zone,
    "autoRecoveredAt" timestamp(3) without time zone,
    "restorePending" boolean DEFAULT false NOT NULL,
    "diskUsedBytes" bigint,
    "diskFreeBytes" bigint,
    "diskDismissedPercent" integer,
    "controlUserId" text,
    "runningSize" text,
    "runningSizeSince" timestamp(3) without time zone,
    size text DEFAULT 'standard'::text NOT NULL,
    "ownConnection" boolean DEFAULT false NOT NULL,
    "homeDiskProvider" text,
    "homeDiskId" text,
    "homeDiskMountTokenId" text,
    "memberBotId" text,
    CONSTRAINT computers_scope_check CHECK ((scope = ANY (ARRAY['team'::text, 'dedicated'::text, 'member'::text])))
);


--
--

CREATE TABLE public.connections (
    id text NOT NULL,
    "spaceId" text,
    "userId" text,
    provider text NOT NULL,
    "displayName" text NOT NULL,
    status text NOT NULL,
    "secretId" text,
    "providerRef" text,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "connectorId" text NOT NULL,
    "organizationId" text,
    CONSTRAINT connections_owner_check CHECK (((("organizationId" IS NULL) AND ("userId" IS NOT NULL) AND ("spaceId" IS NOT NULL)) OR (("organizationId" IS NOT NULL) AND ("userId" IS NULL) AND ("spaceId" IS NULL))))
);


--
--

CREATE TABLE public.deployment_settings (
    id text DEFAULT 'default'::text NOT NULL,
    "ownerUserId" text,
    "defaultModelProvider" text,
    "defaultModelId" text,
    "deploymentModelCredentialCipher" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "computerHost" text,
    "modelCreditsEnabled" boolean DEFAULT false NOT NULL,
    "computerProvider" text,
    "computerProviderCipher" text,
    "deploymentModelProvider" text,
    "deploymentModelId" text,
    "firstAccountCreatedAt" timestamp(3) without time zone,
    "computerHostEnabledAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.device_grants (
    "deviceId" text NOT NULL,
    action text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.device_invocations (
    id text NOT NULL,
    "effectId" text NOT NULL,
    "deviceId" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "runId" text NOT NULL,
    action text NOT NULL,
    "actionVersion" integer NOT NULL,
    input jsonb NOT NULL,
    deadline timestamp(3) without time zone NOT NULL,
    phase text NOT NULL,
    result jsonb,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.email_labels (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    name text NOT NULL,
    color text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.email_sends (
    "userId" text NOT NULL,
    kind text NOT NULL,
    "sentAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.events (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "events_workspaceId_not_null" NOT NULL,
    "threadId" text NOT NULL,
    "botId" text NOT NULL,
    seq integer NOT NULL,
    type text NOT NULL,
    payload jsonb NOT NULL,
    "runId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.external_conversations (
    id text NOT NULL,
    provider text NOT NULL,
    "workspaceId" text NOT NULL,
    "externalKey" text NOT NULL,
    "conversationId" text NOT NULL,
    "displayName" text,
    "participantNames" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "teamChatAmbientEnabled" boolean,
    "teamChatRules" text,
    "automatedSenderPolicies" jsonb DEFAULT '{}'::jsonb NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.external_effects (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "external_effects_workspaceId_not_null" NOT NULL,
    "runId" text NOT NULL,
    kind text NOT NULL,
    "idempotencyKey" text NOT NULL,
    status text NOT NULL,
    request jsonb NOT NULL,
    result jsonb,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "reviewDecision" text,
    "reviewReason" text,
    "reviewModel" text,
    "batchActions" jsonb
);


--
--

CREATE TABLE public.external_messages (
    id text NOT NULL,
    "externalConversationId" text NOT NULL,
    "providerEventId" text NOT NULL,
    kind text DEFAULT 'direct'::text NOT NULL,
    "senderId" text NOT NULL,
    "senderName" text NOT NULL,
    "senderIsBot" boolean DEFAULT false NOT NULL,
    content text NOT NULL,
    "replyThreadId" text,
    "batchContext" text,
    "engagementReason" text,
    "judgedAt" timestamp(3) without time zone,
    status text DEFAULT 'received'::text NOT NULL,
    "runId" text,
    "threadMessageId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.feedback_reports (
    id text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    "runId" text NOT NULL,
    kind text NOT NULL,
    description text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.free_byok_tiers (
    "organizationId" text NOT NULL,
    tier text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.home_deletion_notices (
    "computerId" text NOT NULL,
    "warnedAt" timestamp(3) without time zone,
    "deleteAfter" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.integration_provider_configs (
    id text NOT NULL,
    ciphertext text NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.invitation (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    email text NOT NULL,
    role text,
    status text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "inviterId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.jwks (
    id text NOT NULL,
    "publicKey" text NOT NULL,
    "privateKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "expiresAt" timestamp(3) without time zone,
    alg text,
    crv text
);


--
--

CREATE TABLE public.leases (
    key text NOT NULL,
    fence bigint NOT NULL,
    "expiresAt" timestamp(3) with time zone NOT NULL
);


--
--

CREATE SEQUENCE public.leases_fence_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;


--
--

CREATE TABLE public.mcp_oauth_sessions (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "mcp_oauth_sessions_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    "serverId" text NOT NULL,
    endpoint text NOT NULL,
    "redirectUri" text NOT NULL,
    "oauthCiphertext" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "botId" text
);


--
--

CREATE TABLE public.mcp_server_spaces (
    "serverId" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL
);


--
--

CREATE TABLE public.mcp_servers (
    id text NOT NULL,
    "spaceId" text,
    "userId" text,
    slug text NOT NULL,
    name text NOT NULL,
    description text DEFAULT ''::text NOT NULL,
    transport text NOT NULL,
    endpoint text,
    command text,
    args jsonb DEFAULT '[]'::jsonb NOT NULL,
    env jsonb DEFAULT '{}'::jsonb NOT NULL,
    headers jsonb DEFAULT '{}'::jsonb NOT NULL,
    "secretId" text,
    enabled boolean DEFAULT true NOT NULL,
    revision integer DEFAULT 1 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    files jsonb DEFAULT '{}'::jsonb NOT NULL,
    "healthStatus" text DEFAULT 'unknown'::text NOT NULL,
    "healthMessage" text,
    "healthToolCount" integer,
    "healthCheckedAt" timestamp(3) without time zone,
    "installId" text,
    "allSpaces" boolean DEFAULT false NOT NULL,
    "hasArgs" boolean DEFAULT false NOT NULL,
    "allBots" boolean DEFAULT false NOT NULL,
    "verbatimResults" boolean DEFAULT false NOT NULL,
    "organizationId" text,
    "accountOfId" text,
    CONSTRAINT mcp_servers_owner_check CHECK (((("organizationId" IS NULL) AND ("userId" IS NOT NULL) AND ("spaceId" IS NOT NULL)) OR (("organizationId" IS NOT NULL) AND ("userId" IS NULL) AND ("spaceId" IS NULL))))
);


--
--

CREATE TABLE public.media_charges (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    source text NOT NULL,
    kind text NOT NULL,
    "amountMicros" integer NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.meeting_allowance_uses (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "countedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.meeting_calendar_authorizations (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "sessionId" text
);


--
--

CREATE TABLE public.meeting_calendar_bookings (
    "connectionId" text NOT NULL,
    "eventId" text NOT NULL,
    "sessionId" text NOT NULL,
    "startsAt" timestamp(3) without time zone NOT NULL,
    linked boolean DEFAULT false NOT NULL,
    "configDigest" text NOT NULL,
    "shareTranscript" boolean DEFAULT false NOT NULL
);


--
--

CREATE TABLE public.meeting_calendar_connections (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    "externalCalendarId" text,
    disconnecting boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "eventsDigest" text
);


--
--

CREATE TABLE public.meeting_calendar_rules (
    "connectionId" text NOT NULL,
    scope text NOT NULL,
    "targetId" text NOT NULL,
    "botId" text,
    "eventStartsAt" timestamp(3) without time zone,
    "seriesId" text,
    "shareTranscript" boolean DEFAULT false NOT NULL
);


--
--

CREATE TABLE public.meeting_sessions (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    platform text NOT NULL,
    status text NOT NULL,
    "meetingUrl" text,
    "activeKey" text,
    "externalId" text,
    "recordingId" text,
    "transcriptId" text,
    transcript text,
    error text,
    "requestedAt" timestamp(3) without time zone,
    "receivedAt" timestamp(3) without time zone,
    "closedAt" timestamp(3) without time zone,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "scheduledFor" timestamp(3) without time zone,
    "shareTranscript" boolean DEFAULT false NOT NULL,
    attendees text
);


--
--

CREATE TABLE public.member (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    "userId" text NOT NULL,
    role text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.member_memory_documents (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "memberUserId" text NOT NULL,
    path text NOT NULL,
    content text NOT NULL,
    revision integer DEFAULT 1 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.member_memory_revisions (
    id text NOT NULL,
    "documentId" text NOT NULL,
    revision integer NOT NULL,
    content text NOT NULL,
    "sourceRunId" text,
    "sourceThreadId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.memory_documents (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "memory_documents_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    "botId" text,
    scope text NOT NULL,
    path text NOT NULL,
    content text NOT NULL,
    revision integer DEFAULT 1 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.memory_revisions (
    id text NOT NULL,
    "documentId" text NOT NULL,
    revision integer NOT NULL,
    content text NOT NULL,
    "sourceRunId" text,
    "sourceThreadId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.memory_suggestions (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "proposerUserId" text NOT NULL,
    "sourceRunId" text,
    "sourceThreadId" text,
    content text NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    "reviewerUserId" text,
    "reviewedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    CONSTRAINT memory_suggestions_status_chk CHECK ((status = ANY (ARRAY['pending'::text, 'approved'::text, 'rejected'::text])))
);


--
--

CREATE TABLE public.messages (
    id text NOT NULL,
    "threadId" text NOT NULL,
    seq integer NOT NULL,
    role text NOT NULL,
    blocks jsonb NOT NULL,
    "runId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "botId" text,
    "replyToMessageId" text,
    "clientNonce" text,
    "replyQuote" text,
    "searchTokens" integer[],
    "authorUserId" text,
    "toolHistory" text,
    "nativeCalendarSessionId" text,
    "nativeCalendarDeviceDigest" text,
    "replyQuotes" jsonb,
    "pinnedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.messaging_channel_members (
    id text CONSTRAINT phone_channel_members_id_not_null NOT NULL,
    "channelId" text CONSTRAINT "phone_channel_members_channelId_not_null" NOT NULL,
    address text CONSTRAINT "phone_channel_members_phoneE164_not_null" NOT NULL,
    "identityId" text,
    status text CONSTRAINT phone_channel_members_status_not_null NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP CONSTRAINT "phone_channel_members_createdAt_not_null" NOT NULL,
    "updatedAt" timestamp(3) without time zone CONSTRAINT "phone_channel_members_updatedAt_not_null" NOT NULL
);


--
--

CREATE TABLE public.messaging_channels (
    id text CONSTRAINT phone_channels_id_not_null NOT NULL,
    "threadId" text CONSTRAINT "phone_channels_providerGroupId_not_null" NOT NULL,
    name text,
    "introPostedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP CONSTRAINT "phone_channels_createdAt_not_null" NOT NULL,
    "updatedAt" timestamp(3) without time zone CONSTRAINT "phone_channels_updatedAt_not_null" NOT NULL,
    provider text NOT NULL,
    "rosterSeenAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.messaging_delivery_receipts (
    id text NOT NULL,
    provider text NOT NULL,
    handle text NOT NULL,
    status text NOT NULL,
    transport text,
    "errorCode" text,
    "occurredAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.messaging_identities (
    id text CONSTRAINT phone_identities_id_not_null NOT NULL,
    address text CONSTRAINT "phone_identities_phoneE164_not_null" NOT NULL,
    "userId" text CONSTRAINT "phone_identities_userId_not_null" NOT NULL,
    "spaceId" text CONSTRAINT "phone_identities_workspaceId_not_null" NOT NULL,
    "botId" text CONSTRAINT "phone_identities_botId_not_null" NOT NULL,
    "verifiedAt" timestamp(3) without time zone,
    "lastInboundAt" timestamp(3) without time zone,
    "outboundSinceInbound" integer DEFAULT 0 CONSTRAINT "phone_identities_outboundSinceInbound_not_null" NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP CONSTRAINT "phone_identities_createdAt_not_null" NOT NULL,
    "updatedAt" timestamp(3) without time zone CONSTRAINT "phone_identities_updatedAt_not_null" NOT NULL,
    provider text NOT NULL,
    "dmThreadId" text,
    "installationId" text,
    "capReleaseHandle" text,
    "displayName" text
);


--
--

CREATE TABLE public.messaging_install_sessions (
    id text NOT NULL,
    provider text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL
);


--
--

CREATE TABLE public.messaging_installations (
    id text NOT NULL,
    provider text NOT NULL,
    "workspaceId" text NOT NULL,
    "workspaceName" text NOT NULL,
    ciphertext text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL,
    "ownerAddress" text
);


--
--

CREATE TABLE public.messaging_link_codes (
    id text NOT NULL,
    code text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.messaging_outbound (
    id text CONSTRAINT phone_outbound_id_not_null NOT NULL,
    "idempotencyKey" text CONSTRAINT "phone_outbound_idempotencyKey_not_null" NOT NULL,
    kind text CONSTRAINT phone_outbound_kind_not_null NOT NULL,
    body text CONSTRAINT phone_outbound_body_not_null NOT NULL,
    status text DEFAULT 'pending'::text CONSTRAINT phone_outbound_status_not_null NOT NULL,
    "providerHandle" text,
    "sourceMessageId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP CONSTRAINT "phone_outbound_createdAt_not_null" NOT NULL,
    "updatedAt" timestamp(3) without time zone CONSTRAINT "phone_outbound_updatedAt_not_null" NOT NULL,
    "identityId" text,
    "threadId" text,
    "claimedAt" timestamp(3) without time zone,
    provider text,
    "deliveryStatus" text,
    "deliveryTransport" text,
    "deliveryErrorCode" text,
    "deliveredAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.model_credit_accounts (
    "organizationId" text NOT NULL,
    mode text,
    "balanceMicros" bigint DEFAULT 0 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "pendingCreditCheckout" boolean DEFAULT false NOT NULL,
    "byokFreeUntil" timestamp(3) without time zone,
    "purchaseReadsStarted" bigint DEFAULT 0 NOT NULL,
    "purchaseReadApplied" bigint DEFAULT 0 NOT NULL,
    "auditedMicros" bigint DEFAULT 0 NOT NULL,
    "auditedBefore" timestamp(3) without time zone,
    "grantSpentAt" timestamp(3) without time zone,
    CONSTRAINT model_credit_accounts_mode_check CHECK ((mode = ANY (ARRAY['byok'::text, 'credits'::text])))
);


--
--

CREATE TABLE public.model_credit_entries (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    source text NOT NULL,
    "amountMicros" bigint NOT NULL,
    pending boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "callId" text,
    "userId" text,
    "spaceId" text,
    "runId" text,
    provider text,
    model text,
    "providerRequestId" text,
    usage jsonb,
    "reconciliationState" text,
    "reconciliationAttempts" integer DEFAULT 0 NOT NULL,
    "nextReconcileAt" timestamp(3) without time zone,
    "auditRevision" integer DEFAULT 0 NOT NULL,
    allocations jsonb,
    "fundedMicros" bigint,
    "disputedMicros" bigint DEFAULT 0 NOT NULL,
    "purchaseRead" bigint DEFAULT 0 NOT NULL
);


--
--

CREATE TABLE public.model_credit_lots (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    "amountMicros" bigint NOT NULL,
    "availableMicros" bigint NOT NULL,
    "usedMicros" bigint DEFAULT 0 NOT NULL,
    "expiredMicros" bigint DEFAULT 0 NOT NULL,
    "expiresAt" timestamp(3) without time zone,
    "auditRevision" integer DEFAULT 0 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    CONSTRAINT "model_credit_lots_availableMicros_check" CHECK (("availableMicros" >= 0)),
    CONSTRAINT "model_credit_lots_expiredMicros_check" CHECK (("expiredMicros" >= 0)),
    CONSTRAINT "model_credit_lots_usedMicros_check" CHECK (("usedMicros" >= 0))
);


--
--

CREATE TABLE public.model_oauth_sessions (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    scope text NOT NULL,
    ciphertext text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    error text,
    result jsonb,
    "leaseExpiresAt" timestamp(3) without time zone,
    surface text,
    "connectNumber" integer,
    "leftAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.native_calendar_requests (
    id text NOT NULL,
    "runId" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "sessionId" text NOT NULL,
    "deviceDigest" text NOT NULL,
    status text NOT NULL,
    operation jsonb,
    result jsonb,
    "expiresAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.notification_preferences (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "notification_preferences_workspaceId_not_null" NOT NULL,
    "userId" text NOT NULL,
    finish boolean DEFAULT true NOT NULL,
    help boolean DEFAULT true NOT NULL,
    takeover boolean DEFAULT true NOT NULL
);


--
--

CREATE TABLE public."oauthAccessToken" (
    id text NOT NULL,
    token text NOT NULL,
    "clientId" text NOT NULL,
    "sessionId" text,
    "userId" text,
    "referenceId" text,
    "authorizationCodeId" text,
    resources text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "requestedUserInfoClaims" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "refreshId" text,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    revoked timestamp(3) without time zone,
    confirmation jsonb,
    scopes text[] DEFAULT ARRAY[]::text[] NOT NULL
);


--
--

CREATE TABLE public."oauthClient" (
    id text NOT NULL,
    "clientId" text NOT NULL,
    "clientSecret" text,
    "clientDiscoveryId" text,
    disabled boolean DEFAULT false,
    "skipConsent" boolean,
    "enableEndSession" boolean,
    "subjectType" text,
    scopes text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "clientCredentialsScopes" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "userId" text,
    "createdAt" timestamp(3) without time zone,
    "updatedAt" timestamp(3) without time zone,
    name text,
    uri text,
    icon text,
    contacts text[] DEFAULT ARRAY[]::text[] NOT NULL,
    tos text,
    policy text,
    "softwareId" text,
    "softwareVersion" text,
    "softwareStatement" text,
    "redirectUris" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "postLogoutRedirectUris" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "backchannelLogoutUri" text,
    "backchannelLogoutSessionRequired" boolean,
    "tokenEndpointAuthMethod" text,
    "applicationType" text,
    jwks text,
    "jwksUri" text,
    "grantTypes" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "responseTypes" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "requirePKCE" boolean,
    "dpopBoundAccessTokens" boolean DEFAULT false,
    "referenceId" text,
    metadata jsonb
);


--
--

CREATE TABLE public."oauthClientAssertion" (
    id text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public."oauthClientResource" (
    id text NOT NULL,
    "clientId" text NOT NULL,
    "resourceId" text NOT NULL,
    metadata jsonb,
    "createdAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public."oauthConsent" (
    id text NOT NULL,
    "clientId" text NOT NULL,
    "userId" text,
    "referenceId" text,
    resources text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "requestedUserInfoClaims" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    scopes text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public."oauthRefreshToken" (
    id text NOT NULL,
    token text NOT NULL,
    "clientId" text NOT NULL,
    "sessionId" text,
    "userId" text NOT NULL,
    "referenceId" text,
    "authorizationCodeId" text,
    resources text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "requestedUserInfoClaims" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    revoked timestamp(3) without time zone,
    "rotatedAt" timestamp(3) without time zone,
    "rotationReplayResponse" text,
    "rotationReplayExpiresAt" timestamp(3) without time zone,
    "authTime" timestamp(3) without time zone,
    confirmation jsonb,
    scopes text[] DEFAULT ARRAY[]::text[] NOT NULL
);


--
--

CREATE TABLE public."oauthResource" (
    id text NOT NULL,
    identifier text NOT NULL,
    name text NOT NULL,
    "accessTokenTtl" integer,
    "refreshTokenTtl" integer,
    "signingAlgorithm" text,
    "signingKeyId" text,
    "allowedScopes" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "customClaims" jsonb,
    "dpopBoundAccessTokensRequired" boolean DEFAULT false,
    disabled boolean DEFAULT false,
    "createdAt" timestamp(3) without time zone,
    "updatedAt" timestamp(3) without time zone,
    "policyVersion" integer DEFAULT 1,
    metadata jsonb
);


--
--

CREATE TABLE public.organization (
    id text NOT NULL,
    name text NOT NULL,
    slug text NOT NULL,
    logo text,
    "createdAt" timestamp(3) without time zone NOT NULL,
    metadata text,
    "allowedDomains" text[] DEFAULT ARRAY[]::text[] NOT NULL
);


--
--

CREATE TABLE public.organization_login_grants (
    "loginId" text NOT NULL,
    "botId" text NOT NULL
);


--
--

CREATE TABLE public.organization_logins (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    name text NOT NULL,
    origin text NOT NULL,
    "sessionCipher" text,
    "sessionVersion" integer DEFAULT 0 NOT NULL
);


--
--

CREATE TABLE public.organization_model_connections (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    provider text NOT NULL,
    "modelId" text NOT NULL,
    label text NOT NULL,
    "secretId" text NOT NULL,
    ciphertext text NOT NULL,
    "supportsImages" boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.page_apps (
    id text NOT NULL,
    "pageId" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "sessionId" text,
    "tokenHash" text NOT NULL,
    abilities text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "lastUsedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.page_comments (
    id text NOT NULL,
    "pageId" text NOT NULL,
    "authorId" text,
    version integer NOT NULL,
    section text NOT NULL,
    body text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "resolvedAt" timestamp(3) without time zone,
    "sectionOccurrence" integer
);


--
--

CREATE TABLE public.page_grants (
    id text NOT NULL,
    "pageId" text NOT NULL,
    "recipientEmail" text NOT NULL,
    "userId" text,
    bound boolean DEFAULT false NOT NULL,
    "firstVersion" integer NOT NULL
);


--
--

CREATE TABLE public.page_images (
    id text NOT NULL,
    "pageId" text NOT NULL,
    "spaceId" text NOT NULL,
    hash text NOT NULL,
    "mimeType" text NOT NULL,
    width integer NOT NULL,
    height integer NOT NULL,
    size integer NOT NULL,
    "storageKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.page_reader_states (
    id text NOT NULL,
    "pageId" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "values" jsonb NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.page_revision_requests (
    id text NOT NULL,
    "commentId" text NOT NULL,
    "retryOf" text,
    "requesterId" text NOT NULL,
    "grantId" text,
    status text DEFAULT 'pending'::text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "draftSource" text,
    "draftCode" text,
    "resultVersion" integer,
    "consentSpaceId" text
);


--
--

CREATE TABLE public.page_versions (
    id text NOT NULL,
    "pageId" text NOT NULL,
    version integer NOT NULL,
    title text NOT NULL,
    source text NOT NULL,
    code text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    images jsonb,
    abilities text[] DEFAULT ARRAY[]::text[] NOT NULL
);


--
--

CREATE TABLE public.pages (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text,
    "groupId" text,
    title text NOT NULL,
    visibility text DEFAULT 'private'::text NOT NULL,
    "shareTokenHash" text,
    "shareSecretId" text,
    "pinnedAt" timestamp(3) without time zone,
    "currentVersion" integer DEFAULT 1 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    icon text,
    "iconColor" text,
    "memberUserId" text
);


--
--

CREATE TABLE public.partner_sales (
    "invoiceId" text NOT NULL,
    "customerId" text NOT NULL,
    "invoiceCreatedAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "reportedAt" timestamp(3) without time zone,
    "refundedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.passkey (
    id text NOT NULL,
    name text,
    "publicKey" text NOT NULL,
    "userId" text NOT NULL,
    "credentialID" text NOT NULL,
    counter integer NOT NULL,
    "deviceType" text NOT NULL,
    "backedUp" boolean NOT NULL,
    transports text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP,
    aaguid text
);


--
--

CREATE TABLE public.payment_wallets (
    id text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    status text NOT NULL,
    ciphertext text NOT NULL,
    "verificationUrl" text,
    "userCode" text,
    "expiresAt" timestamp(3) without time zone,
    "nextPollAt" timestamp(3) without time zone,
    "pollIntervalMs" integer,
    "refreshAt" timestamp(3) without time zone,
    "connectedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.payments (
    id text NOT NULL,
    "operationKey" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    site text NOT NULL,
    amount integer NOT NULL,
    currency text NOT NULL,
    "releasedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.phone_calls (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    "runId" text NOT NULL,
    "lineId" text,
    provider text NOT NULL,
    "externalId" text,
    "toNumber" text NOT NULL,
    "toLabel" text NOT NULL,
    goal text NOT NULL,
    facts jsonb DEFAULT '[]'::jsonb NOT NULL,
    language text,
    status text NOT NULL,
    "endReason" text,
    outcome text,
    transcript jsonb DEFAULT '[]'::jsonb NOT NULL,
    "streamTokenHash" text NOT NULL,
    "maxSeconds" integer NOT NULL,
    "connectedAt" timestamp(3) without time zone,
    "endedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.phone_lines (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    "externalId" text NOT NULL,
    number text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.plugin_submissions (
    id text NOT NULL,
    email text NOT NULL,
    name text NOT NULL,
    website text,
    logo text,
    source text,
    description text NOT NULL,
    testing text,
    status text DEFAULT 'pending'::text NOT NULL,
    reason text,
    "pinnedSource" text,
    "hasConnector" boolean DEFAULT false NOT NULL,
    "skillCount" integer DEFAULT 0 NOT NULL,
    "reviewedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    claim text,
    "confirmToken" text,
    "confirmExpiresAt" timestamp(3) without time zone,
    "pageSubmissionId" text,
    endpoint text,
    actions jsonb
);


--
--

CREATE TABLE public.pruned_message_nonces (
    "threadId" text NOT NULL,
    "clientNonce" text NOT NULL,
    "messageId" text NOT NULL,
    seq integer NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.purchases (
    id text NOT NULL,
    "operationKey" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    "threadGeneration" integer NOT NULL,
    provider text NOT NULL,
    "remoteId" text NOT NULL,
    "merchantName" text NOT NULL,
    "merchantUrl" text NOT NULL,
    amount integer NOT NULL,
    currency text NOT NULL,
    status text NOT NULL,
    "approvalUrl" text,
    "nextPollAt" timestamp(3) without time zone,
    "wokenStatus" text,
    "cardCiphertext" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "credentialType" text DEFAULT 'card'::text NOT NULL,
    "merchantAccountId" text,
    "paymentChallenge" text,
    "requestCiphertext" text,
    "tokenCiphertext" text
);


--
--

CREATE TABLE public.push_registrations (
    "userId" text NOT NULL,
    "tokenDigest" text NOT NULL,
    "sessionId" text NOT NULL,
    ciphertext text NOT NULL,
    presentation text,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public."rateLimit" (
    id text NOT NULL,
    key text NOT NULL,
    count integer NOT NULL,
    "lastRequest" bigint NOT NULL
);


--
--

CREATE TABLE public.referral_codes (
    code text NOT NULL,
    "organizationId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.referrals (
    "organizationId" text NOT NULL,
    "referrerOrganizationId" text NOT NULL,
    "rewardedAt" timestamp(3) without time zone,
    "cardFingerprint" text,
    outcome text
);


--
--

CREATE TABLE public.routine_items (
    id text NOT NULL,
    "routineId" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "itemKey" text NOT NULL,
    decision public."RoutineItemDecision" NOT NULL,
    "decidedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.routines (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "routines_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    name text NOT NULL,
    prompt text NOT NULL,
    timezone text DEFAULT 'UTC'::text NOT NULL,
    active boolean DEFAULT false NOT NULL,
    notify boolean DEFAULT true NOT NULL,
    "lastRunAt" timestamp(3) without time zone,
    "nextRunAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    crons text[] NOT NULL,
    "webhookEnabled" boolean DEFAULT false NOT NULL,
    "threadId" text,
    "githubEnabled" boolean DEFAULT false NOT NULL,
    "messageProvider" text,
    "modelProvider" text,
    "modelId" text,
    "thinkingLevel" text,
    watch jsonb,
    "watchState" jsonb,
    "accountFailures" integer DEFAULT 0 NOT NULL,
    "emailSenders" text,
    "inChat" boolean DEFAULT false NOT NULL,
    "resumeOnRestore" boolean DEFAULT false NOT NULL,
    "failurePausedAt" timestamp(3) without time zone,
    "computerPromptHash" text,
    "endsAt" timestamp(3) without time zone,
    "failurePaused" boolean DEFAULT false NOT NULL,
    "eventFilters" jsonb DEFAULT '{}'::jsonb NOT NULL,
    "memberUserId" text,
    "rememberItems" boolean DEFAULT false NOT NULL
);


--
--

CREATE TABLE public.runs (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "runs_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    "taskId" text NOT NULL,
    "userId" text NOT NULL,
    status text NOT NULL,
    trigger text NOT NULL,
    "modelProvider" text,
    "modelId" text,
    error text,
    "leaseOwner" text,
    "leaseFence" integer DEFAULT 0 NOT NULL,
    "leaseExpiresAt" timestamp(3) without time zone,
    checkpoint text,
    "clientNonce" text,
    "startedAt" timestamp(3) without time zone,
    "completedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "sourceMessageId" text,
    "routineId" text,
    "botOutcomeReturnedAt" timestamp(3) without time zone,
    "messagingMirroredAt" timestamp(3) without time zone,
    "thinkingLevel" text,
    "modelPinned" boolean DEFAULT false NOT NULL,
    "retryOfRunId" text,
    "wakeAt" timestamp(3) without time zone,
    "firstResponseAt" timestamp(3) without time zone,
    "lateSince" timestamp(3) without time zone,
    "groupReplyOptional" boolean DEFAULT false NOT NULL,
    "computerUseStartedAt" timestamp(3) without time zone,
    "delegatedFromRunId" text,
    "promptVersion" text,
    "browserEgressRoute" text,
    "browserEgressDeviceId" text
);


--
--

CREATE TABLE public.scim_connection_bindings (
    id text NOT NULL,
    "connectionId" text NOT NULL,
    "connectionKey" text NOT NULL,
    "provisioningDomainId" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "decommissionedAt" timestamp(3) without time zone,
    "decommissionStatus" text DEFAULT 'active'::text NOT NULL,
    "decommissionCursorUserId" text,
    "decommissionReconciledUserCount" integer DEFAULT 0 CONSTRAINT "scim_connection_bindings_decommissionReconciledUserCou_not_null" NOT NULL,
    "decommissionBatchCount" integer DEFAULT 0 NOT NULL,
    "decommissionRevision" integer DEFAULT 0 NOT NULL,
    "decommissionCompletedAt" timestamp(3) without time zone,
    "decommissionLeaseId" text,
    "decommissionLeaseExpiresAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.scim_group_members (
    id text NOT NULL,
    "connectionId" text NOT NULL,
    "groupId" text NOT NULL,
    "scimUserId" text NOT NULL,
    "membershipKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.scim_groups (
    id text NOT NULL,
    "connectionId" text NOT NULL,
    "provisioningDomainId" text NOT NULL,
    revision integer DEFAULT 0 NOT NULL,
    "displayName" text NOT NULL,
    "displayNameKey" text NOT NULL,
    "externalId" text,
    "externalIdKey" text,
    "orderKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.scim_identity_tombstones (
    id text NOT NULL,
    "connectionId" text NOT NULL,
    "provisioningDomainId" text NOT NULL,
    "externalId" text NOT NULL,
    "externalIdKey" text NOT NULL,
    "userId" text NOT NULL,
    profile text NOT NULL,
    "deletedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.scim_projection_grants (
    id text NOT NULL,
    "connectionId" text NOT NULL,
    "provisioningDomainId" text NOT NULL,
    "scimUserId" text NOT NULL,
    "userId" text NOT NULL,
    "sourceKind" text NOT NULL,
    "sourceId" text NOT NULL,
    "sourceValue" text,
    role text NOT NULL,
    "grantKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.scim_subjects (
    id text NOT NULL,
    "userId" text NOT NULL,
    "profileSourceId" text,
    revision integer NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.scim_users (
    id text NOT NULL,
    "connectionId" text NOT NULL,
    "provisioningDomainId" text NOT NULL,
    "userId" text NOT NULL,
    "connectionUserKey" text NOT NULL,
    "userName" text NOT NULL,
    "userNameKey" text NOT NULL,
    "primaryEmail" text NOT NULL,
    "workEmailValueIndex" text NOT NULL,
    "emailValueIndex" text NOT NULL,
    "displayName" text NOT NULL,
    "formattedName" text NOT NULL,
    "givenName" text,
    "familyName" text,
    "serializedEmails" text NOT NULL,
    "serializedAttributes" text,
    "externalId" text,
    "externalIdKey" text,
    active boolean NOT NULL,
    "orderKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.scratchpad_items (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "scratchpad_items_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    title text NOT NULL,
    status text DEFAULT 'open'::text NOT NULL,
    notes text DEFAULT ''::text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "memberUserId" text
);


--
--

CREATE TABLE public.secrets (
    id text NOT NULL,
    "userId" text,
    "spaceId" text,
    kind text NOT NULL,
    ciphertext text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "organizationId" text,
    CONSTRAINT secrets_owner_check CHECK (((("organizationId" IS NULL) AND ("userId" IS NOT NULL)) OR (("organizationId" IS NOT NULL) AND ("userId" IS NULL) AND ("spaceId" IS NULL)))),
    CONSTRAINT secrets_scope_check CHECK (((kind <> ALL (ARRAY['model'::text, 'voice'::text])) OR ("spaceId" IS NULL)))
);


--
--

CREATE TABLE public.security_events (
    id text NOT NULL,
    type text NOT NULL,
    "userId" text,
    "spaceId" text,
    ip text,
    "userAgent" text,
    metadata jsonb DEFAULT '{}'::jsonb NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.session (
    id text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    token text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "ipAddress" text,
    "userAgent" text,
    "userId" text NOT NULL,
    "activeOrganizationId" text
);


--
--

CREATE TABLE public.sidebar_pins (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "pageId" text,
    "position" double precision NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "collectionId" text,
    CONSTRAINT sidebar_pins_target_xor_check CHECK ((("pageId" IS NOT NULL) <> ("collectionId" IS NOT NULL)))
);


--
--

CREATE TABLE public.signup_surveys (
    "userId" text NOT NULL,
    reason text,
    use text,
    "teamSize" text,
    source text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.space_invites (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "tokenHash" text NOT NULL,
    "createdByUserId" text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "acceptedAt" timestamp(3) without time zone,
    "acceptedByUserId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.space_keys (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    version integer NOT NULL,
    "masterKeyId" text NOT NULL,
    "wrappedKey" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.space_members (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "organizationId" text NOT NULL,
    "userId" text NOT NULL,
    "createdAt" timestamp(3) without time zone NOT NULL,
    role text DEFAULT 'member'::text NOT NULL,
    "organizationModelConnectionId" text,
    "organizationModelProvider" text,
    "organizationModelId" text
);


--
--

CREATE TABLE public.space_memory_configs (
    id text CONSTRAINT workspace_memory_configs_id_not_null NOT NULL,
    "spaceId" text CONSTRAINT "workspace_memory_configs_workspaceId_not_null" NOT NULL,
    "userId" text CONSTRAINT "workspace_memory_configs_userId_not_null" NOT NULL,
    "secretId" text CONSTRAINT "workspace_memory_configs_secretId_not_null" NOT NULL,
    "defaultMemoryScope" text DEFAULT 'isolated'::text CONSTRAINT "workspace_memory_configs_defaultMemoryScope_not_null" NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP CONSTRAINT "workspace_memory_configs_createdAt_not_null" NOT NULL,
    "updatedAt" timestamp(3) without time zone CONSTRAINT "workspace_memory_configs_updatedAt_not_null" NOT NULL,
    provider text CONSTRAINT workspace_memory_configs_provider_not_null NOT NULL,
    settings jsonb CONSTRAINT workspace_memory_configs_settings_not_null NOT NULL,
    CONSTRAINT "workspace_memory_configs_defaultMemoryScope_check" CHECK (("defaultMemoryScope" = ANY (ARRAY['isolated'::text, 'shared'::text])))
);


--
--

CREATE TABLE public.space_model_preferences (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "credentialId" text NOT NULL,
    "modelId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "thinkingLevel" text
);


--
--

CREATE TABLE public.space_model_role_choices (
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    role text NOT NULL,
    "position" integer NOT NULL,
    provider text NOT NULL,
    "modelId" text NOT NULL,
    "thinkingLevel" text,
    "credentialId" text,
    "creditOfferingId" text,
    CONSTRAINT space_model_role_funding_choice CHECK ((("credentialId" IS NULL) OR ("creditOfferingId" IS NULL)))
);


--
--

CREATE TABLE public.space_policies (
    "spaceId" text NOT NULL,
    "modelProvider" text,
    "modelId" text,
    "membersCreateBots" boolean DEFAULT true NOT NULL,
    "restrictTools" boolean DEFAULT false NOT NULL,
    "allowedTools" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.space_setting_overrides (
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    setting text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.space_voice_preferences (
    id text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "credentialId" text NOT NULL,
    "voiceId" text DEFAULT ''::text NOT NULL,
    "isDefault" boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "speechModel" text
);


--
--

CREATE TABLE public.spaces (
    id text NOT NULL,
    "organizationId" text NOT NULL,
    name text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "isDefault" boolean DEFAULT false NOT NULL,
    "createdByUserId" text,
    "deletingAt" timestamp(3) without time zone,
    "deletionClaimId" text,
    "deletionAttemptId" text,
    "computerSize" text,
    "pausedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.speech_costs (
    id text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "callId" text,
    provider text NOT NULL,
    operation text NOT NULL,
    model text NOT NULL,
    unit text NOT NULL,
    units double precision,
    "billableUnits" jsonb,
    "observedModel" text,
    "observedUnit" text,
    "accountedMicros" bigint NOT NULL,
    "confirmationSource" text,
    "confirmationReference" text,
    "reservedMicros" bigint NOT NULL,
    "costMicros" bigint,
    "microsPerUnit" double precision NOT NULL,
    "pricingSource" text NOT NULL,
    "pricingVersion" text NOT NULL,
    "providerRequestId" text,
    state text DEFAULT 'pending'::text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT now() NOT NULL,
    "updatedAt" timestamp(3) without time zone DEFAULT now() NOT NULL,
    "organizationId" text,
    CONSTRAINT "speech_costs_accountedMicros_check" CHECK (("accountedMicros" >= 0)),
    CONSTRAINT "speech_costs_reservedMicros_check" CHECK (("reservedMicros" > 0)),
    CONSTRAINT speech_costs_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'unresolved'::text, 'estimated'::text, 'confirmed'::text])))
);


--
--

CREATE TABLE public.spending_limits (
    "userId" text NOT NULL,
    amount integer NOT NULL,
    currency text NOT NULL,
    period text NOT NULL,
    "startsAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.steering_messages (
    id text NOT NULL,
    "messageId" text NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    "runId" text,
    "claimedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "originTrigger" text,
    "modelProvider" text,
    "modelId" text,
    "thinkingLevel" text
);


--
--

CREATE TABLE public.task_callbacks (
    id text NOT NULL,
    "taskId" text NOT NULL,
    "spaceId" text NOT NULL,
    "userId" text NOT NULL,
    "issuerKeyId" text NOT NULL,
    url text NOT NULL,
    "deliveredRunId" text,
    "deliveredStatus" text,
    "deliveredAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.tasks (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "tasks_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "threadId" text NOT NULL,
    "userId" text NOT NULL,
    prompt text NOT NULL,
    status text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.taught_skills (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "taught_skills_workspaceId_not_null" NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    name text DEFAULT ''::text NOT NULL,
    goal text NOT NULL,
    status text NOT NULL,
    playbook jsonb DEFAULT '{}'::jsonb NOT NULL,
    recording jsonb DEFAULT '{"events": [], "snapshots": []}'::jsonb NOT NULL,
    "startedAt" timestamp(3) without time zone,
    "expiresAt" timestamp(3) without time zone,
    "stoppedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "memberUserId" text
);


--
--

CREATE TABLE public.thread_reads (
    "threadId" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    unread boolean DEFAULT false NOT NULL,
    "lastReadSeq" integer DEFAULT '-1'::integer NOT NULL,
    "snoozedUntil" timestamp(3) without time zone
);


--
--

CREATE TABLE public.threads (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "threads_workspaceId_not_null" NOT NULL,
    "botId" text,
    "userId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "nextEventSeq" integer DEFAULT 0 NOT NULL,
    "nextMessageSeq" integer DEFAULT 0 NOT NULL,
    "historyCompactedUpToSeq" integer,
    "groupId" text,
    "historyCompactionSummary" text,
    "historyCompactionGeneration" integer DEFAULT 0 NOT NULL,
    "externalConversationId" text,
    "historyCompactionRetryAfterSeq" integer,
    "helperBotId" text,
    "memberBotId" text,
    "memberUserId" text,
    CONSTRAINT threads_member_pair_chk CHECK (((("memberBotId" IS NULL) OR ("memberUserId" IS NOT NULL)) AND (("memberUserId" IS NULL) OR ("memberBotId" IS NOT NULL) OR ("helperBotId" IS NOT NULL)))),
    CONSTRAINT threads_owner_chk CHECK ((num_nonnulls("botId", "groupId", "externalConversationId", "helperBotId", "memberBotId") = 1))
);


--
--

CREATE TABLE public.ticket_comments (
    id text NOT NULL,
    "ticketId" text NOT NULL,
    "spaceId" text NOT NULL,
    "authorBotId" text,
    "authorUserId" text,
    body text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.tickets (
    id text NOT NULL,
    "boardId" text NOT NULL,
    "spaceId" text NOT NULL,
    number integer NOT NULL,
    title text NOT NULL,
    description text,
    status text DEFAULT 'todo'::text NOT NULL,
    priority text,
    "assigneeBotId" text,
    "createdByBotId" text,
    "createdByUserId" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "completedAt" timestamp(3) without time zone,
    "archivedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.trusted_link_sites (
    id text NOT NULL,
    "userId" text NOT NULL,
    site text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.usage_records (
    id text NOT NULL,
    "spaceId" text CONSTRAINT "usage_records_workspaceId_not_null" NOT NULL,
    "botId" text,
    "userId" text NOT NULL,
    "runId" text,
    provider text NOT NULL,
    model text NOT NULL,
    "inputTokens" integer,
    "outputTokens" integer,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "cacheReadTokens" integer,
    "cacheWriteTokens" integer,
    "cacheWrite1hTokens" integer,
    "reasoningTokens" integer,
    "totalTokens" integer,
    "costUsd" double precision,
    "costSource" text,
    "pricingVersion" text,
    "usageSource" text,
    "callId" text,
    "operationId" text,
    "operationKind" text DEFAULT 'answer'::text NOT NULL,
    "parentRunId" text,
    "agentId" text,
    "providerRequestId" text,
    currency text DEFAULT 'usd'::text NOT NULL,
    "auditRevision" integer DEFAULT 0 NOT NULL,
    "pricingSnapshot" jsonb,
    "fundingSource" text DEFAULT 'customer'::text NOT NULL,
    billing text
);


--
--

CREATE TABLE public."user" (
    id text NOT NULL,
    name text NOT NULL,
    email text NOT NULL,
    "emailVerified" boolean DEFAULT false NOT NULL,
    image text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "avatarStyle" text DEFAULT 'organic'::text NOT NULL,
    timezone text,
    "marketingEmailOptOutAt" timestamp(3) without time zone,
    locale text,
    "billingTrialUsedAt" timestamp(3) without time zone,
    "botAvatarSet" text DEFAULT 'organic'::text NOT NULL,
    "byokTrialUsedAt" timestamp(3) without time zone,
    "byokTrialCheckoutOrganizationId" text,
    "byokTrialCheckoutExpiresAt" timestamp(3) without time zone,
    "deactivatedAt" timestamp(3) without time zone,
    "modelCreditCapMicros" bigint,
    "botEmailDailyLimit" integer DEFAULT 10 NOT NULL,
    "botEmailRepliesEnabled" boolean DEFAULT false NOT NULL,
    "botEmailAllowedRecipients" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "signupSurface" text,
    "signupUtmSource" text,
    "signupUtmMedium" text,
    "signupUtmCampaign" text,
    "signupUtmContent" text,
    "signupUtmTerm" text,
    "signupReferringDomain" text,
    labs text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "signupPartnerClickId" text,
    "modelConnectStarts" integer DEFAULT 0 NOT NULL,
    "pendingCreditsConnect" integer,
    "composerModelPicker" boolean,
    "streamReplies" boolean,
    "notificationSounds" boolean DEFAULT false NOT NULL,
    "computerSize" text,
    "modelCreditGrantedAt" timestamp(3) without time zone,
    "hiddenBuiltinSkills" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    CONSTRAINT "user_botEmailDailyLimit_check" CHECK ((("botEmailDailyLimit" >= 0) AND ("botEmailDailyLimit" <= 1000))),
    CONSTRAINT user_model_credit_cap_nonnegative CHECK ((("modelCreditCapMicros" IS NULL) OR ("modelCreditCapMicros" >= 0)))
);


--
--

CREATE TABLE public.user_action_approval_rules (
    id text NOT NULL,
    "userId" text NOT NULL,
    effect text NOT NULL,
    "matchKind" text NOT NULL,
    "matchValue" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.user_action_auto_review_preferences (
    "userId" text NOT NULL,
    enabled boolean DEFAULT false NOT NULL,
    "skipApprovals" boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.user_device_connections (
    "deviceId" text NOT NULL,
    "connectionId" text NOT NULL,
    address text NOT NULL,
    "connectedAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "heartbeatAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.user_devices (
    id text NOT NULL,
    "userId" text NOT NULL,
    name text NOT NULL,
    platform text NOT NULL,
    "tokenHash" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "lastSeenAt" timestamp(3) without time zone,
    "revokedAt" timestamp(3) without time zone,
    "sessionId" text,
    "revokedBy" text,
    kind text DEFAULT 'computer'::text NOT NULL,
    CONSTRAINT user_devices_kind CHECK ((kind = ANY (ARRAY['computer'::text, 'mobile'::text])))
);


--
--

CREATE TABLE public.user_model_credentials (
    id text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    label text NOT NULL,
    "secretId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    "supportsImages" boolean DEFAULT false NOT NULL
);


--
--

CREATE TABLE public.user_model_preferences (
    "userId" text NOT NULL,
    "credentialId" text NOT NULL,
    "modelId" text,
    "thinkingLevel" text,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.user_model_role_choices (
    "userId" text NOT NULL,
    role text NOT NULL,
    "position" integer NOT NULL,
    provider text NOT NULL,
    "modelId" text NOT NULL,
    "thinkingLevel" text,
    "credentialId" text,
    "creditOfferingId" text,
    CONSTRAINT user_model_role_funding_choice CHECK ((("credentialId" IS NULL) OR ("creditOfferingId" IS NULL)))
);


--
--

CREATE TABLE public.user_voice_credentials (
    id text NOT NULL,
    "userId" text NOT NULL,
    provider text NOT NULL,
    "secretId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.user_voice_preferences (
    "userId" text NOT NULL,
    "credentialId" text NOT NULL,
    "voiceId" text DEFAULT ''::text NOT NULL,
    "speechModel" text,
    "isDefault" boolean DEFAULT false NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL
);


--
--

CREATE TABLE public.vault_credential_bots (
    id text NOT NULL,
    "credentialId" text NOT NULL,
    "botId" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.vault_credential_limits (
    id text NOT NULL,
    "credentialId" text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.vault_credentials (
    id text NOT NULL,
    "userId" text NOT NULL,
    "spaceId" text,
    name text NOT NULL,
    origin text NOT NULL,
    auth jsonb NOT NULL,
    ciphertext text NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL,
    "updatedAt" timestamp(3) without time zone NOT NULL,
    title text DEFAULT ''::text NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    policy text DEFAULT 'allow'::text NOT NULL,
    "alsoOn" text[] DEFAULT ARRAY[]::text[] NOT NULL,
    "codesStoppedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.verification (
    id text NOT NULL,
    identifier text NOT NULL,
    value text NOT NULL,
    "expiresAt" timestamp(3) without time zone NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP,
    "updatedAt" timestamp(3) without time zone
);


--
--

CREATE TABLE public.work_activity_start_tokens (
    "tokenDigest" text NOT NULL,
    "userId" text NOT NULL,
    "sessionId" text NOT NULL,
    ciphertext text NOT NULL,
    "startedAt" timestamp(3) without time zone,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE public.work_activity_tokens (
    "tokenDigest" text NOT NULL,
    "userId" text NOT NULL,
    "sessionId" text NOT NULL,
    ciphertext text NOT NULL,
    "lastState" text,
    "lastWaiting" integer DEFAULT 0 NOT NULL,
    "createdAt" timestamp(3) without time zone DEFAULT CURRENT_TIMESTAMP NOT NULL
);


--
--

CREATE TABLE rakazo_private.rls_bypass_keys (
    digest bytea NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);


--
--

ALTER TABLE ONLY public.access_grants
    ADD CONSTRAINT access_grants_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.account
    ADD CONSTRAINT account_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.action_approval_rules
    ADD CONSTRAINT action_approval_rules_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.action_auto_review_preferences
    ADD CONSTRAINT action_auto_review_preferences_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.agent_connections
    ADD CONSTRAINT agent_connections_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.agent_homes
    ADD CONSTRAINT agent_homes_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.agent_imports
    ADD CONSTRAINT agent_imports_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.agent_secrets
    ADD CONSTRAINT agent_secrets_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.agent_skill_spaces
    ADD CONSTRAINT agent_skill_spaces_pkey PRIMARY KEY ("skillId", "spaceId");


--
--

ALTER TABLE ONLY public.agent_skills
    ADD CONSTRAINT agent_skills_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.ai_data_consents
    ADD CONSTRAINT ai_data_consents_pkey PRIMARY KEY ("userId", "spaceId", "recipientKey");


--
--

ALTER TABLE ONLY public.ai_data_declines
    ADD CONSTRAINT ai_data_declines_pkey PRIMARY KEY ("userId", "spaceId", "recipientKey");


--
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT api_keys_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT artifacts_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.attempts
    ADD CONSTRAINT attempts_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.audit_event_forwarding
    ADD CONSTRAINT audit_event_forwarding_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.audit_events
    ADD CONSTRAINT audit_events_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.billing_accounts
    ADD CONSTRAINT billing_accounts_pkey PRIMARY KEY ("organizationId");


--
--

ALTER TABLE ONLY public.billing_audit_events
    ADD CONSTRAINT billing_audit_events_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.billing_audit_events
    ADD CONSTRAINT billing_audit_events_source_key UNIQUE (source);


--
--

ALTER TABLE ONLY public.boards
    ADD CONSTRAINT boards_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_deletions
    ADD CONSTRAINT bot_deletions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_email_addresses
    ADD CONSTRAINT bot_email_addresses_pkey PRIMARY KEY (name);


--
--

ALTER TABLE ONLY public.bot_email_message_labels
    ADD CONSTRAINT bot_email_message_labels_pkey PRIMARY KEY ("messageId", "labelId");


--
--

ALTER TABLE ONLY public.bot_email_messages
    ADD CONSTRAINT bot_email_messages_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_email_sends
    ADD CONSTRAINT bot_email_sends_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_mcp_servers
    ADD CONSTRAINT bot_mcp_servers_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_secrets
    ADD CONSTRAINT bot_secrets_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_sections
    ADD CONSTRAINT bot_sections_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bot_template_shares
    ADD CONSTRAINT bot_template_shares_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.bots
    ADD CONSTRAINT bots_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.browser_profiles
    ADD CONSTRAINT browser_profiles_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.call_push_devices
    ADD CONSTRAINT "call_push_devices_expoTokenDigest_key" UNIQUE ("expoTokenDigest");


--
--

ALTER TABLE ONLY public.call_push_devices
    ADD CONSTRAINT call_push_devices_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.call_push_devices
    ADD CONSTRAINT "call_push_devices_voipTokenDigest_key" UNIQUE ("voipTokenDigest");


--
--

ALTER TABLE ONLY public.capability_install_spaces
    ADD CONSTRAINT capability_install_spaces_pkey PRIMARY KEY ("installId", "spaceId");


--
--

ALTER TABLE ONLY public.capability_installs
    ADD CONSTRAINT capability_installs_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.chat_group_members
    ADD CONSTRAINT chat_group_members_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.chat_groups
    ADD CONSTRAINT chat_groups_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.cloud_agents
    ADD CONSTRAINT cloud_agents_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.collection_record_activities
    ADD CONSTRAINT collection_record_activities_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.collection_record_keys
    ADD CONSTRAINT collection_record_keys_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.collection_record_relations
    ADD CONSTRAINT collection_record_relations_pkey PRIMARY KEY ("fromRecordId", "fieldId", "toRecordId");


--
--

ALTER TABLE ONLY public.collection_records
    ADD CONSTRAINT collection_records_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.collections
    ADD CONSTRAINT collections_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.computer_allowance_grants
    ADD CONSTRAINT computer_allowance_grants_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.computer_execution_leases
    ADD CONSTRAINT computer_execution_leases_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.computer_home_versions
    ADD CONSTRAINT computer_home_versions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.computer_runs
    ADD CONSTRAINT computer_runs_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.computer_updates
    ADD CONSTRAINT computer_updates_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.computers
    ADD CONSTRAINT computers_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.connections
    ADD CONSTRAINT connections_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.deployment_settings
    ADD CONSTRAINT deployment_settings_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.device_grants
    ADD CONSTRAINT device_grants_pkey PRIMARY KEY ("deviceId", action);


--
--

ALTER TABLE ONLY public.device_invocations
    ADD CONSTRAINT device_invocations_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.email_labels
    ADD CONSTRAINT email_labels_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.email_sends
    ADD CONSTRAINT email_sends_pkey PRIMARY KEY ("userId", kind);


--
--

ALTER TABLE ONLY public.events
    ADD CONSTRAINT events_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.external_conversations
    ADD CONSTRAINT external_conversations_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.external_effects
    ADD CONSTRAINT external_effects_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.external_messages
    ADD CONSTRAINT external_messages_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.feedback_reports
    ADD CONSTRAINT feedback_reports_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.free_byok_tiers
    ADD CONSTRAINT free_byok_tiers_pkey PRIMARY KEY ("organizationId", tier);


--
--

ALTER TABLE ONLY public.home_deletion_notices
    ADD CONSTRAINT home_deletion_notices_pkey PRIMARY KEY ("computerId");


--
--

ALTER TABLE ONLY public.integration_provider_configs
    ADD CONSTRAINT integration_provider_configs_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.invitation
    ADD CONSTRAINT invitation_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.jwks
    ADD CONSTRAINT jwks_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.leases
    ADD CONSTRAINT leases_pkey PRIMARY KEY (key);


--
--

ALTER TABLE ONLY public.mcp_oauth_sessions
    ADD CONSTRAINT mcp_oauth_sessions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.mcp_server_spaces
    ADD CONSTRAINT mcp_server_spaces_pkey PRIMARY KEY ("serverId", "spaceId");


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT mcp_servers_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.media_charges
    ADD CONSTRAINT media_charges_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.meeting_allowance_uses
    ADD CONSTRAINT meeting_allowance_uses_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.meeting_calendar_authorizations
    ADD CONSTRAINT meeting_calendar_authorizations_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.meeting_calendar_authorizations
    ADD CONSTRAINT "meeting_calendar_authorizations_spaceId_userId_key" UNIQUE ("spaceId", "userId");


--
--

ALTER TABLE ONLY public.meeting_calendar_bookings
    ADD CONSTRAINT meeting_calendar_bookings_pkey PRIMARY KEY ("connectionId", "eventId");


--
--

ALTER TABLE ONLY public.meeting_calendar_connections
    ADD CONSTRAINT meeting_calendar_connections_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.meeting_calendar_connections
    ADD CONSTRAINT "meeting_calendar_connections_provider_externalCalendarId_key" UNIQUE (provider, "externalCalendarId");


--
--

ALTER TABLE ONLY public.meeting_calendar_connections
    ADD CONSTRAINT "meeting_calendar_connections_spaceId_userId_key" UNIQUE ("spaceId", "userId");


--
--

ALTER TABLE ONLY public.meeting_calendar_rules
    ADD CONSTRAINT meeting_calendar_rules_pkey PRIMARY KEY ("connectionId", scope, "targetId");


--
--

ALTER TABLE ONLY public.meeting_sessions
    ADD CONSTRAINT "meeting_sessions_activeKey_key" UNIQUE ("activeKey");


--
--

ALTER TABLE ONLY public.meeting_sessions
    ADD CONSTRAINT meeting_sessions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.meeting_sessions
    ADD CONSTRAINT "meeting_sessions_provider_externalId_key" UNIQUE (provider, "externalId");


--
--

ALTER TABLE ONLY public.member_memory_documents
    ADD CONSTRAINT member_memory_documents_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.member_memory_revisions
    ADD CONSTRAINT member_memory_revisions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.member
    ADD CONSTRAINT member_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.memory_documents
    ADD CONSTRAINT memory_documents_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.memory_revisions
    ADD CONSTRAINT memory_revisions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.memory_suggestions
    ADD CONSTRAINT memory_suggestions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messages
    ADD CONSTRAINT messages_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_channel_members
    ADD CONSTRAINT messaging_channel_members_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_channels
    ADD CONSTRAINT messaging_channels_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_delivery_receipts
    ADD CONSTRAINT messaging_delivery_receipts_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_identities
    ADD CONSTRAINT messaging_identities_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_install_sessions
    ADD CONSTRAINT messaging_install_sessions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_installations
    ADD CONSTRAINT messaging_installations_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_link_codes
    ADD CONSTRAINT messaging_link_codes_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.messaging_outbound
    ADD CONSTRAINT messaging_outbound_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.model_credit_accounts
    ADD CONSTRAINT model_credit_accounts_pkey PRIMARY KEY ("organizationId");


--
--

ALTER TABLE ONLY public.model_credit_entries
    ADD CONSTRAINT model_credit_entries_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.model_credit_entries
    ADD CONSTRAINT model_credit_entries_source_key UNIQUE (source);


--
--

ALTER TABLE ONLY public.model_credit_lots
    ADD CONSTRAINT model_credit_lots_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.model_oauth_sessions
    ADD CONSTRAINT model_oauth_sessions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.native_calendar_requests
    ADD CONSTRAINT native_calendar_requests_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.notification_preferences
    ADD CONSTRAINT notification_preferences_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthAccessToken"
    ADD CONSTRAINT "oauthAccessToken_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthClientAssertion"
    ADD CONSTRAINT "oauthClientAssertion_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthClientResource"
    ADD CONSTRAINT "oauthClientResource_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthClient"
    ADD CONSTRAINT "oauthClient_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthConsent"
    ADD CONSTRAINT "oauthConsent_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthRefreshToken"
    ADD CONSTRAINT "oauthRefreshToken_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public."oauthResource"
    ADD CONSTRAINT "oauthResource_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.organization_login_grants
    ADD CONSTRAINT organization_login_grants_pkey PRIMARY KEY ("loginId", "botId");


--
--

ALTER TABLE ONLY public.organization_logins
    ADD CONSTRAINT organization_logins_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.organization_model_connections
    ADD CONSTRAINT organization_model_connections_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.organization
    ADD CONSTRAINT organization_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_apps
    ADD CONSTRAINT page_apps_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_comments
    ADD CONSTRAINT page_comments_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_grants
    ADD CONSTRAINT page_grants_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_images
    ADD CONSTRAINT page_images_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_reader_states
    ADD CONSTRAINT page_reader_states_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_revision_requests
    ADD CONSTRAINT page_revision_requests_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.page_versions
    ADD CONSTRAINT page_versions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.pages
    ADD CONSTRAINT pages_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.partner_sales
    ADD CONSTRAINT partner_sales_pkey PRIMARY KEY ("invoiceId");


--
--

ALTER TABLE ONLY public.passkey
    ADD CONSTRAINT passkey_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.payment_wallets
    ADD CONSTRAINT payment_wallets_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.payments
    ADD CONSTRAINT payments_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.phone_calls
    ADD CONSTRAINT phone_calls_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.phone_lines
    ADD CONSTRAINT phone_lines_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.plugin_submissions
    ADD CONSTRAINT plugin_submissions_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.pruned_message_nonces
    ADD CONSTRAINT pruned_message_nonces_pkey PRIMARY KEY ("threadId", "clientNonce");


--
--

ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.push_registrations
    ADD CONSTRAINT push_registrations_pkey PRIMARY KEY ("userId", "tokenDigest");


--
--

ALTER TABLE ONLY public.push_registrations
    ADD CONSTRAINT "push_registrations_tokenDigest_key" UNIQUE ("tokenDigest");


--
--

ALTER TABLE ONLY public."rateLimit"
    ADD CONSTRAINT "rateLimit_pkey" PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.referral_codes
    ADD CONSTRAINT referral_codes_pkey PRIMARY KEY (code);


--
--

ALTER TABLE ONLY public.referrals
    ADD CONSTRAINT referrals_pkey PRIMARY KEY ("organizationId");


--
--

ALTER TABLE ONLY public.routine_items
    ADD CONSTRAINT routine_items_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.routines
    ADD CONSTRAINT routines_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT runs_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_connection_bindings
    ADD CONSTRAINT scim_connection_bindings_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_group_members
    ADD CONSTRAINT scim_group_members_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_groups
    ADD CONSTRAINT scim_groups_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_identity_tombstones
    ADD CONSTRAINT scim_identity_tombstones_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_projection_grants
    ADD CONSTRAINT scim_projection_grants_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_subjects
    ADD CONSTRAINT scim_subjects_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scim_users
    ADD CONSTRAINT scim_users_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.scratchpad_items
    ADD CONSTRAINT scratchpad_items_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.secrets
    ADD CONSTRAINT secrets_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.security_events
    ADD CONSTRAINT security_events_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.session
    ADD CONSTRAINT session_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.sidebar_pins
    ADD CONSTRAINT sidebar_pins_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.signup_surveys
    ADD CONSTRAINT signup_surveys_pkey PRIMARY KEY ("userId");


--
--

ALTER TABLE ONLY public.space_invites
    ADD CONSTRAINT space_invites_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.space_keys
    ADD CONSTRAINT space_keys_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.space_members
    ADD CONSTRAINT space_members_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.space_memory_configs
    ADD CONSTRAINT space_memory_configs_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.space_model_preferences
    ADD CONSTRAINT space_model_preferences_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.space_model_role_choices
    ADD CONSTRAINT space_model_role_choices_pkey PRIMARY KEY ("spaceId", "userId", role, "position");


--
--

ALTER TABLE ONLY public.space_policies
    ADD CONSTRAINT space_policies_pkey PRIMARY KEY ("spaceId");


--
--

ALTER TABLE ONLY public.space_setting_overrides
    ADD CONSTRAINT space_setting_overrides_pkey PRIMARY KEY ("spaceId", "userId", setting);


--
--

ALTER TABLE ONLY public.space_voice_preferences
    ADD CONSTRAINT space_voice_preferences_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.spaces
    ADD CONSTRAINT spaces_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.speech_costs
    ADD CONSTRAINT "speech_costs_confirmationReference_key" UNIQUE ("confirmationReference");


--
--

ALTER TABLE ONLY public.speech_costs
    ADD CONSTRAINT speech_costs_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.spending_limits
    ADD CONSTRAINT spending_limits_pkey PRIMARY KEY ("userId");


--
--

ALTER TABLE ONLY public.steering_messages
    ADD CONSTRAINT steering_messages_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.task_callbacks
    ADD CONSTRAINT task_callbacks_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT tasks_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.taught_skills
    ADD CONSTRAINT taught_skills_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.thread_reads
    ADD CONSTRAINT thread_reads_pkey PRIMARY KEY ("threadId", "userId");


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT threads_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.ticket_comments
    ADD CONSTRAINT ticket_comments_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.tickets
    ADD CONSTRAINT tickets_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.trusted_link_sites
    ADD CONSTRAINT trusted_link_sites_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.usage_records
    ADD CONSTRAINT usage_records_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.user_action_approval_rules
    ADD CONSTRAINT user_action_approval_rules_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.user_action_auto_review_preferences
    ADD CONSTRAINT user_action_auto_review_preferences_pkey PRIMARY KEY ("userId");


--
--

ALTER TABLE ONLY public.user_device_connections
    ADD CONSTRAINT user_device_connections_pkey PRIMARY KEY ("deviceId");


--
--

ALTER TABLE ONLY public.user_devices
    ADD CONSTRAINT user_devices_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.user_model_credentials
    ADD CONSTRAINT user_model_credentials_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.user_model_preferences
    ADD CONSTRAINT user_model_preferences_pkey PRIMARY KEY ("userId", "credentialId");


--
--

ALTER TABLE ONLY public.user_model_role_choices
    ADD CONSTRAINT user_model_role_choices_pkey PRIMARY KEY ("userId", role, "position");


--
--

ALTER TABLE ONLY public."user"
    ADD CONSTRAINT user_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.user_voice_credentials
    ADD CONSTRAINT user_voice_credentials_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.user_voice_preferences
    ADD CONSTRAINT user_voice_preferences_pkey PRIMARY KEY ("userId", "credentialId");


--
--

ALTER TABLE ONLY public.vault_credential_bots
    ADD CONSTRAINT vault_credential_bots_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.vault_credential_limits
    ADD CONSTRAINT vault_credential_limits_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.vault_credentials
    ADD CONSTRAINT vault_credentials_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.verification
    ADD CONSTRAINT verification_pkey PRIMARY KEY (id);


--
--

ALTER TABLE ONLY public.work_activity_start_tokens
    ADD CONSTRAINT work_activity_start_tokens_pkey PRIMARY KEY ("tokenDigest");


--
--

ALTER TABLE ONLY public.work_activity_tokens
    ADD CONSTRAINT work_activity_tokens_pkey PRIMARY KEY ("tokenDigest");


--
--

ALTER TABLE ONLY rakazo_private.rls_bypass_keys
    ADD CONSTRAINT rls_bypass_keys_pkey PRIMARY KEY (digest);


--
--

CREATE UNIQUE INDEX access_grants_code_email_key ON public.access_grants USING btree (code, email);


--
--

CREATE INDEX "access_grants_createdAt_idx" ON public.access_grants USING btree ("createdAt");


--
--

CREATE INDEX access_grants_email_idx ON public.access_grants USING btree (email);


--
--

CREATE INDEX "account_userId_idx" ON public.account USING btree ("userId");


--
--

CREATE UNIQUE INDEX "action_approval_rules_spaceId_createdByUserId_effect_matchK_key" ON public.action_approval_rules USING btree ("spaceId", "createdByUserId", effect, "matchKind", "matchValue");


--
--

CREATE INDEX "action_approval_rules_spaceId_createdByUserId_idx" ON public.action_approval_rules USING btree ("spaceId", "createdByUserId");


--
--

CREATE UNIQUE INDEX "action_auto_review_preferences_spaceId_userId_key" ON public.action_auto_review_preferences USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX "agent_connections_requesterBotId_targetBotId_key" ON public.agent_connections USING btree ("requesterBotId", "targetBotId");


--
--

CREATE INDEX "agent_connections_targetBotId_status_idx" ON public.agent_connections USING btree ("targetBotId", status);


--
--

CREATE UNIQUE INDEX "agent_homes_botId_key" ON public.agent_homes USING btree ("botId");


--
--

CREATE INDEX "agent_imports_botId_createdAt_idx" ON public.agent_imports USING btree ("botId", "createdAt");


--
--

CREATE UNIQUE INDEX "agent_imports_spaceId_userId_importKey_key" ON public.agent_imports USING btree ("spaceId", "userId", "importKey");


--
--

CREATE UNIQUE INDEX "agent_secrets_secretId_key" ON public.agent_secrets USING btree ("secretId");


--
--

CREATE UNIQUE INDEX "agent_secrets_spaceId_name_key" ON public.agent_secrets USING btree ("spaceId", name);


--
--

CREATE INDEX "agent_secrets_spaceId_updatedAt_idx" ON public.agent_secrets USING btree ("spaceId", "updatedAt");


--
--

CREATE INDEX "agent_skill_spaces_spaceId_userId_idx" ON public.agent_skill_spaces USING btree ("spaceId", "userId");


--
--

CREATE INDEX "agent_skills_installId_idx" ON public.agent_skills USING btree ("installId");


--
--

CREATE INDEX "agent_skills_organizationId_idx" ON public.agent_skills USING btree ("organizationId");


--
--

CREATE UNIQUE INDEX agent_skills_organization_name_key ON public.agent_skills USING btree ("organizationId", lower(name)) WHERE ("organizationId" IS NOT NULL);


--
--

CREATE INDEX "agent_skills_spaceId_userId_idx" ON public.agent_skills USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX "agent_skills_spaceId_userId_name_lower_key" ON public.agent_skills USING btree ("spaceId", "userId", lower(name));


--
--

CREATE INDEX "agent_skills_userId_idx" ON public.agent_skills USING btree ("userId");


--
--

CREATE INDEX "api_keys_configId_idx" ON public.api_keys USING btree ("configId");


--
--

CREATE INDEX api_keys_key_idx ON public.api_keys USING btree (key);


--
--

CREATE INDEX "api_keys_referenceId_idx" ON public.api_keys USING btree ("referenceId");


--
--

CREATE UNIQUE INDEX artifacts_family_version_key ON public.artifacts USING btree (COALESCE("rootArtifactId", id), version);


--
--

CREATE INDEX "artifacts_groupId_idx" ON public.artifacts USING btree ("groupId");


--
--

CREATE UNIQUE INDEX "artifacts_meetingSessionId_key" ON public.artifacts USING btree ("meetingSessionId");


--
--

CREATE INDEX "artifacts_rootArtifactId_idx" ON public.artifacts USING btree ("rootArtifactId");


--
--

CREATE INDEX "artifacts_spaceId_botId_idx" ON public.artifacts USING btree ("spaceId", "botId");


--
--

CREATE INDEX "artifacts_spaceId_botId_memberUserId_idx" ON public.artifacts USING btree ("spaceId", "botId", "memberUserId");


--
--

CREATE UNIQUE INDEX "artifacts_spaceId_userId_clientNonce_key" ON public.artifacts USING btree ("spaceId", "userId", "clientNonce");


--
--

CREATE INDEX "attempts_runId_idx" ON public.attempts USING btree ("runId");


--
--

CREATE INDEX "audit_events_createdAt_idx" ON public.audit_events USING btree ("createdAt");


--
--

CREATE INDEX "audit_events_organizationId_createdAt_idx" ON public.audit_events USING btree ("organizationId", "createdAt");


--
--

CREATE INDEX "audit_events_targetType_targetId_createdAt_idx" ON public.audit_events USING btree ("targetType", "targetId", "createdAt");


--
--

CREATE UNIQUE INDEX "billing_accounts_customerId_key" ON public.billing_accounts USING btree ("customerId");


--
--

CREATE INDEX "billing_audit_events_callId_createdAt_idx" ON public.billing_audit_events USING btree ("callId", "createdAt");


--
--

CREATE INDEX "billing_audit_events_organizationId_amountMicros_idx" ON public.billing_audit_events USING btree ("organizationId", "amountMicros");


--
--

CREATE INDEX "billing_audit_events_organizationId_createdAt_idx" ON public.billing_audit_events USING btree ("organizationId", "createdAt");


--
--

CREATE INDEX billing_audit_events_user_credit_amount_idx ON public.billing_audit_events USING btree ("userId", "amountMicros") WHERE (("callId" IS NOT NULL) AND (source ~~ 'credit:%'::text));


--
--

CREATE UNIQUE INDEX "boards_spaceId_key" ON public.boards USING btree ("spaceId");


--
--

CREATE INDEX "bot_deletions_spaceId_deletedAt_idx" ON public.bot_deletions USING btree ("spaceId", "deletedAt");


--
--

CREATE UNIQUE INDEX "bot_email_addresses_botId_key" ON public.bot_email_addresses USING btree ("botId");


--
--

CREATE INDEX "bot_email_message_labels_labelId_idx" ON public.bot_email_message_labels USING btree ("labelId");


--
--

CREATE UNIQUE INDEX "bot_email_messages_botId_key_key" ON public.bot_email_messages USING btree ("botId", key);


--
--

CREATE INDEX "bot_email_messages_botId_messageId_idx" ON public.bot_email_messages USING btree ("botId", "messageId");


--
--

CREATE INDEX "bot_email_messages_botId_receivedAt_active_idx" ON public.bot_email_messages USING btree ("botId", "receivedAt" DESC) WHERE ("archivedAt" IS NULL);


--
--

CREATE INDEX "bot_email_messages_botId_receivedAt_idx" ON public.bot_email_messages USING btree ("botId", "receivedAt");


--
--

CREATE INDEX "bot_email_messages_botId_threadId_receivedAt_idx" ON public.bot_email_messages USING btree ("botId", "threadId", "receivedAt");


--
--

CREATE INDEX "bot_email_sends_userId_sentAt_idx" ON public.bot_email_sends USING btree ("userId", "sentAt");


--
--

CREATE UNIQUE INDEX "bot_mcp_servers_botId_serverId_userId_key" ON public.bot_mcp_servers USING btree ("botId", "serverId", "userId");


--
--

CREATE INDEX "bot_mcp_servers_spaceId_userId_botId_idx" ON public.bot_mcp_servers USING btree ("spaceId", "userId", "botId");


--
--

CREATE INDEX "bot_secrets_botId_idx" ON public.bot_secrets USING btree ("botId");


--
--

CREATE INDEX "bot_secrets_spaceId_idx" ON public.bot_secrets USING btree ("spaceId");


--
--

CREATE UNIQUE INDEX "bot_secrets_userId_spaceId_botId_name_key" ON public.bot_secrets USING btree ("userId", "spaceId", "botId", name);


--
--

CREATE UNIQUE INDEX "bot_sections_spaceId_userId_name_key" ON public.bot_sections USING btree ("spaceId", "userId", name);


--
--

CREATE INDEX "bot_sections_spaceId_userId_position_createdAt_idx" ON public.bot_sections USING btree ("spaceId", "userId", "position", "createdAt");


--
--

CREATE INDEX "bot_template_shares_botId_status_idx" ON public.bot_template_shares USING btree ("botId", status);


--
--

CREATE INDEX "bot_template_shares_status_reviewedAt_idx" ON public.bot_template_shares USING btree (status, "reviewedAt" DESC);


--
--

CREATE INDEX "bot_template_shares_templateId_status_idx" ON public.bot_template_shares USING btree ("templateId", status);


--
--

CREATE INDEX "bots_computerId_idx" ON public.bots USING btree ("computerId");


--
--

CREATE INDEX "bots_modelCredentialId_idx" ON public.bots USING btree ("modelCredentialId");


--
--

CREATE INDEX "bots_parentBotId_idx" ON public.bots USING btree ("parentBotId");


--
--

CREATE INDEX "bots_sectionId_idx" ON public.bots USING btree ("sectionId");


--
--

CREATE UNIQUE INDEX "bots_spaceId_spawnKey_key" ON public.bots USING btree ("spaceId", "spawnKey");


--
--

CREATE INDEX "bots_spaceId_userId_archivedAt_pinned_updatedAt_idx" ON public.bots USING btree ("spaceId", "userId", "archivedAt", pinned, "updatedAt");


--
--

CREATE UNIQUE INDEX "browser_profiles_botId_key" ON public.browser_profiles USING btree ("botId");


--
--

CREATE INDEX "call_push_devices_userId_sessionId_idx" ON public.call_push_devices USING btree ("userId", "sessionId");


--
--

CREATE INDEX "capability_install_spaces_spaceId_userId_idx" ON public.capability_install_spaces USING btree ("spaceId", "userId");


--
--

CREATE INDEX "capability_installs_organizationId_idx" ON public.capability_installs USING btree ("organizationId");


--
--

CREATE UNIQUE INDEX capability_installs_organization_plugin_source_key ON public.capability_installs USING btree ("organizationId", source) WHERE (("organizationId" IS NOT NULL) AND (kind = 'plugin'::text));


--
--

CREATE INDEX "capability_installs_spaceId_userId_idx" ON public.capability_installs USING btree ("spaceId", "userId");


--
--

CREATE INDEX "chat_group_members_botId_idx" ON public.chat_group_members USING btree ("botId");


--
--

CREATE UNIQUE INDEX "chat_group_members_groupId_botId_key" ON public.chat_group_members USING btree ("groupId", "botId");


--
--

CREATE INDEX "chat_groups_sectionId_idx" ON public.chat_groups USING btree ("sectionId");


--
--

CREATE INDEX "chat_groups_spaceId_userId_archivedAt_pinned_updatedAt_idx" ON public.chat_groups USING btree ("spaceId", "userId", "archivedAt", pinned, "updatedAt");


--
--

CREATE UNIQUE INDEX "cloud_agents_operationKey_key" ON public.cloud_agents USING btree ("operationKey");


--
--

CREATE INDEX "cloud_agents_providerKey_nextPollAt_idx" ON public.cloud_agents USING btree ("providerKey", "nextPollAt");


--
--

CREATE INDEX "cloud_agents_spaceId_userId_id_idx" ON public.cloud_agents USING btree ("spaceId", "userId", id);


--
--

CREATE UNIQUE INDEX "collection_record_activities_recordId_kind_sourceId_key" ON public.collection_record_activities USING btree ("recordId", kind, "sourceId");


--
--

CREATE INDEX "collection_record_activities_recordId_occurredAt_idx" ON public.collection_record_activities USING btree ("recordId", "occurredAt");


--
--

CREATE UNIQUE INDEX "collection_record_keys_collectionId_kind_value_key" ON public.collection_record_keys USING btree ("collectionId", kind, value);


--
--

CREATE INDEX "collection_record_keys_recordId_idx" ON public.collection_record_keys USING btree ("recordId");


--
--

CREATE INDEX "collection_record_keys_spaceId_kind_value_idx" ON public.collection_record_keys USING btree ("spaceId", kind, value);


--
--

CREATE INDEX "collection_record_relations_toRecordId_idx" ON public.collection_record_relations USING btree ("toRecordId");


--
--

CREATE INDEX "collection_records_collectionId_archivedAt_updatedAt_idx" ON public.collection_records USING btree ("collectionId", "archivedAt", "updatedAt");


--
--

CREATE INDEX "collection_records_spaceId_startsAt_idx" ON public.collection_records USING btree ("spaceId", "startsAt");


--
--

CREATE INDEX "collections_spaceId_archivedAt_updatedAt_idx" ON public.collections USING btree ("spaceId", "archivedAt", "updatedAt");


--
--

CREATE UNIQUE INDEX "collections_spaceId_kind_memberUserId_key" ON public.collections USING btree ("spaceId", kind, "memberUserId") NULLS NOT DISTINCT WHERE (kind IS NOT NULL);


--
--

CREATE INDEX "computer_allowance_grants_organizationId_createdAt_idx" ON public.computer_allowance_grants USING btree ("organizationId", "createdAt");


--
--

CREATE INDEX "computer_execution_leases_botId_expiresAt_idx" ON public.computer_execution_leases USING btree ("botId", "expiresAt");


--
--

CREATE UNIQUE INDEX "computer_execution_leases_computerId_botId_key" ON public.computer_execution_leases USING btree ("computerId", "botId");


--
--

CREATE INDEX "computer_execution_leases_computerId_expiresAt_idx" ON public.computer_execution_leases USING btree ("computerId", "expiresAt");


--
--

CREATE INDEX "computer_execution_leases_runId_idx" ON public.computer_execution_leases USING btree ("runId");


--
--

CREATE INDEX "computer_home_versions_computerId_savedAt_idx" ON public.computer_home_versions USING btree ("computerId", "savedAt");


--
--

CREATE UNIQUE INDEX "computer_home_versions_storageId_revision_key" ON public.computer_home_versions USING btree ("storageId", revision);


--
--

CREATE UNIQUE INDEX "computer_runs_computerId_startedAt_key" ON public.computer_runs USING btree ("computerId", "startedAt");


--
--

CREATE INDEX computer_runs_open_idx ON public.computer_runs USING btree ("computerId") WHERE ("endedAt" IS NULL);


--
--

CREATE INDEX "computer_runs_spaceId_userId_startedAt_idx" ON public.computer_runs USING btree ("spaceId", "userId", "startedAt");


--
--

CREATE INDEX "computer_updates_computerId_createdAt_idx" ON public.computer_updates USING btree ("computerId", "createdAt");


--
--

CREATE INDEX "computer_updates_status_updatedAt_idx" ON public.computer_updates USING btree (status, "updatedAt");


--
--

CREATE INDEX "computers_controlLeaseExpiresAt_id_idx" ON public.computers USING btree ("controlLeaseExpiresAt", id) WHERE ("controlLeaseId" IS NOT NULL);


--
--

CREATE UNIQUE INDEX "computers_homeDiskId_key" ON public.computers USING btree ("homeDiskId");


--
--

CREATE UNIQUE INDEX "computers_homeKey_key" ON public.computers USING btree ("homeKey");


--
--

CREATE UNIQUE INDEX "computers_homeStorageId_key" ON public.computers USING btree ("homeStorageId");


--
--

CREATE INDEX "computers_memberBotId_idx" ON public.computers USING btree ("memberBotId");


--
--

CREATE UNIQUE INDEX "computers_scopeKey_key" ON public.computers USING btree ("scopeKey");


--
--

CREATE INDEX "computers_spaceId_scope_idx" ON public.computers USING btree ("spaceId", scope);


--
--

CREATE INDEX "computers_userId_idx" ON public.computers USING btree ("userId");


--
--

CREATE INDEX "connections_organizationId_idx" ON public.connections USING btree ("organizationId");


--
--

CREATE UNIQUE INDEX connections_organization_name_key ON public.connections USING btree ("organizationId", lower("displayName")) WHERE (("organizationId" IS NOT NULL) AND (status <> 'revoked'::text));


--
--

CREATE INDEX "connections_spaceId_userId_connectorId_idx" ON public.connections USING btree ("spaceId", "userId", "connectorId");


--
--

CREATE INDEX "device_invocations_deviceId_phase_idx" ON public.device_invocations USING btree ("deviceId", phase);


--
--

CREATE UNIQUE INDEX "device_invocations_effectId_key" ON public.device_invocations USING btree ("effectId");


--
--

CREATE UNIQUE INDEX "email_labels_botId_name_key" ON public.email_labels USING btree ("botId", name);


--
--

CREATE INDEX "email_labels_spaceId_botId_idx" ON public.email_labels USING btree ("spaceId", "botId");


--
--

CREATE INDEX "events_runId_type_seq_idx" ON public.events USING btree ("runId", type, seq);


--
--

CREATE INDEX "events_spaceId_createdAt_idx" ON public.events USING btree ("spaceId", "createdAt");


--
--

CREATE UNIQUE INDEX "events_threadId_seq_key" ON public.events USING btree ("threadId", seq);


--
--

CREATE UNIQUE INDEX "external_conversations_provider_workspaceId_externalKey_key" ON public.external_conversations USING btree (provider, "workspaceId", "externalKey");


--
--

CREATE INDEX "external_conversations_spaceId_botId_idx" ON public.external_conversations USING btree ("spaceId", "botId");


--
--

CREATE UNIQUE INDEX "external_effects_idempotencyKey_key" ON public.external_effects USING btree ("idempotencyKey");


--
--

CREATE INDEX "external_effects_kind_status_updatedAt_idx" ON public.external_effects USING btree (kind, status, "updatedAt");


--
--

CREATE INDEX "external_effects_runId_status_idx" ON public.external_effects USING btree ("runId", status);


--
--

CREATE INDEX "external_effects_spaceId_kind_status_idx" ON public.external_effects USING btree ("spaceId", kind, status);


--
--

CREATE UNIQUE INDEX "external_messages_externalConversationId_providerEventId_key" ON public.external_messages USING btree ("externalConversationId", "providerEventId");


--
--

CREATE INDEX "external_messages_externalConversationId_senderId_judgedAt_idx" ON public.external_messages USING btree ("externalConversationId", "senderId", "judgedAt");


--
--

CREATE INDEX "external_messages_externalConversationId_senderIsBot_create_idx" ON public.external_messages USING btree ("externalConversationId", "senderIsBot", "createdAt");


--
--

CREATE INDEX "external_messages_externalConversationId_status_createdAt_idx" ON public.external_messages USING btree ("externalConversationId", status, "createdAt");


--
--

CREATE UNIQUE INDEX "external_messages_runId_key" ON public.external_messages USING btree ("runId");


--
--

CREATE INDEX "external_messages_status_updatedAt_idx" ON public.external_messages USING btree (status, "updatedAt");


--
--

CREATE UNIQUE INDEX "external_messages_threadMessageId_key" ON public.external_messages USING btree ("threadMessageId");


--
--

CREATE INDEX "feedback_reports_createdAt_idx" ON public.feedback_reports USING btree ("createdAt");


--
--

CREATE INDEX "feedback_reports_userId_createdAt_idx" ON public.feedback_reports USING btree ("userId", "createdAt");


--
--

CREATE INDEX invitation_email_idx ON public.invitation USING btree (email);


--
--

CREATE INDEX "invitation_organizationId_idx" ON public.invitation USING btree ("organizationId");


--
--

CREATE INDEX "mcp_oauth_sessions_spaceId_userId_createdAt_idx" ON public.mcp_oauth_sessions USING btree ("spaceId", "userId", "createdAt");


--
--

CREATE INDEX "mcp_server_spaces_spaceId_userId_idx" ON public.mcp_server_spaces USING btree ("spaceId", "userId");


--
--

CREATE INDEX "mcp_servers_accountOfId_idx" ON public.mcp_servers USING btree ("accountOfId");


--
--

CREATE INDEX "mcp_servers_installId_idx" ON public.mcp_servers USING btree ("installId");


--
--

CREATE UNIQUE INDEX "mcp_servers_organizationId_slug_key" ON public.mcp_servers USING btree ("organizationId", slug);


--
--

CREATE INDEX "mcp_servers_spaceId_userId_idx" ON public.mcp_servers USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX "mcp_servers_spaceId_userId_slug_key" ON public.mcp_servers USING btree ("spaceId", "userId", slug);


--
--

CREATE INDEX "media_charges_organizationId_createdAt_idx" ON public.media_charges USING btree ("organizationId", "createdAt");


--
--

CREATE UNIQUE INDEX media_charges_source_key ON public.media_charges USING btree (source);


--
--

CREATE INDEX "meeting_allowance_uses_spaceId_countedAt_idx" ON public.meeting_allowance_uses USING btree ("spaceId", "countedAt");


--
--

CREATE INDEX "meeting_calendar_bookings_sessionId_idx" ON public.meeting_calendar_bookings USING btree ("sessionId");


--
--

CREATE INDEX meeting_sessions_shared_recent ON public.meeting_sessions USING btree ("spaceId", "botId", "closedAt" DESC, id DESC) WHERE ("shareTranscript" AND ("closedAt" IS NOT NULL) AND (status = ANY (ARRAY['processing'::text, 'ready'::text])));


--
--

CREATE INDEX "meeting_sessions_spaceId_createdAt_idx" ON public.meeting_sessions USING btree ("spaceId", "createdAt");


--
--

CREATE INDEX "meeting_sessions_spaceId_scheduledFor_idx" ON public.meeting_sessions USING btree ("spaceId", "scheduledFor");


--
--

CREATE INDEX "meeting_sessions_spaceId_userId_botId_createdAt_idx" ON public.meeting_sessions USING btree ("spaceId", "userId", "botId", "createdAt");


--
--

CREATE INDEX "meeting_sessions_userId_idx" ON public.meeting_sessions USING btree ("userId");


--
--

CREATE INDEX "member_memory_documents_botId_idx" ON public.member_memory_documents USING btree ("botId");


--
--

CREATE UNIQUE INDEX "member_memory_documents_spaceId_botId_memberUserId_path_key" ON public.member_memory_documents USING btree ("spaceId", "botId", "memberUserId", path);


--
--

CREATE INDEX "member_memory_documents_spaceId_memberUserId_idx" ON public.member_memory_documents USING btree ("spaceId", "memberUserId");


--
--

CREATE INDEX "member_memory_revisions_documentId_revision_idx" ON public.member_memory_revisions USING btree ("documentId", revision);


--
--

CREATE INDEX "member_organizationId_idx" ON public.member USING btree ("organizationId");


--
--

CREATE UNIQUE INDEX "member_organizationId_userId_key" ON public.member USING btree ("organizationId", "userId");


--
--

CREATE INDEX "member_userId_idx" ON public.member USING btree ("userId");


--
--

CREATE UNIQUE INDEX "memory_documents_spaceId_scope_botId_path_key" ON public.memory_documents USING btree ("spaceId", scope, "botId", path);


--
--

CREATE INDEX "memory_documents_spaceId_userId_idx" ON public.memory_documents USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX "memory_revisions_documentId_revision_key" ON public.memory_revisions USING btree ("documentId", revision);


--
--

CREATE INDEX "memory_suggestions_spaceId_botId_status_idx" ON public.memory_suggestions USING btree ("spaceId", "botId", status);


--
--

CREATE INDEX "memory_suggestions_spaceId_proposerUserId_idx" ON public.memory_suggestions USING btree ("spaceId", "proposerUserId");


--
--

CREATE INDEX messages_call_recovery_idx ON public.messages USING btree (((blocks #> ARRAY['0'::text, 'status'::text])), "createdAt") WHERE ((role = 'bot'::text) AND ("clientNonce" ~~ 'call:%'::text) AND ("clientNonce" ~~ '%:request'::text));


--
--

CREATE INDEX messages_history_search_products_idx ON public.messages USING gin (to_tsvector('simple'::regconfig, (((((((((jsonb_path_query_array(blocks, '$[*]?((((@."kind" == "text" || @."kind" == "channel_message") || @."kind" == "bot_message_received") || @."kind" == "bot_message_sent") || @."kind" == "handoff")."text"'::jsonpath))::text || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "subagent")."task"'::jsonpath))::text) || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "subagent")."result"'::jsonpath))::text) || translate((jsonb_path_query_array(blocks, '$[*]?(@."kind" == "file" || @."kind" == "image")."name"'::jsonpath))::text, '._-'::text, '   '::text)) || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "steps")."steps"[*]."label"'::jsonpath))::text) || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "steps")."steps"[*]."note"'::jsonpath))::text) || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "products")."items"[*]."title"'::jsonpath))::text) || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "products")."items"[*]."price"'::jsonpath))::text) || (jsonb_path_query_array(blocks, '$[*]?(@."kind" == "products")."items"[*]."store"'::jsonpath))::text)));


--
--

CREATE INDEX messages_mcp_approval_thread_idx ON public.messages USING btree ("threadId", "createdAt" DESC) WHERE (blocks @> '[{"kind": "mcp_approval"}]'::jsonb);


--
--

CREATE INDEX "messages_replyToMessageId_idx" ON public.messages USING btree ("replyToMessageId");


--
--

CREATE INDEX "messages_runId_seq_idx" ON public.messages USING btree ("runId", seq);


--
--

CREATE INDEX "messages_searchTokens_idx" ON public.messages USING gin ("searchTokens");


--
--

CREATE UNIQUE INDEX "messages_threadId_clientNonce_key" ON public.messages USING btree ("threadId", "clientNonce");


--
--

CREATE UNIQUE INDEX "messages_threadId_seq_key" ON public.messages USING btree ("threadId", seq);


--
--

CREATE INDEX messages_thread_pins_idx ON public.messages USING btree ("threadId", "pinnedAt" DESC, seq DESC) WHERE ("pinnedAt" IS NOT NULL);


--
--

CREATE INDEX messages_tool_work_idx ON public.messages USING btree ("threadId", seq) WHERE ((role = 'bot'::text) AND jsonb_path_exists(blocks, '$[*]?(@."kind" == "steps")'::jsonpath));


--
--

CREATE UNIQUE INDEX "messaging_channel_members_channelId_address_key" ON public.messaging_channel_members USING btree ("channelId", address);


--
--

CREATE INDEX "messaging_channel_members_identityId_idx" ON public.messaging_channel_members USING btree ("identityId");


--
--

CREATE UNIQUE INDEX "messaging_channels_threadId_key" ON public.messaging_channels USING btree ("threadId");


--
--

CREATE UNIQUE INDEX messaging_delivery_receipts_provider_handle_key ON public.messaging_delivery_receipts USING btree (provider, handle);


--
--

CREATE INDEX "messaging_delivery_receipts_updatedAt_idx" ON public.messaging_delivery_receipts USING btree ("updatedAt");


--
--

CREATE UNIQUE INDEX "messaging_identities_botId_userId_key" ON public.messaging_identities USING btree ("botId", "userId");


--
--

CREATE INDEX "messaging_identities_installationId_idx" ON public.messaging_identities USING btree ("installationId");


--
--

CREATE UNIQUE INDEX messaging_identities_provider_address_key ON public.messaging_identities USING btree (provider, address);


--
--

CREATE INDEX "messaging_identities_userId_idx" ON public.messaging_identities USING btree ("userId");


--
--

CREATE INDEX "messaging_install_sessions_expiresAt_idx" ON public.messaging_install_sessions USING btree ("expiresAt");


--
--

CREATE UNIQUE INDEX "messaging_installations_provider_workspaceId_key" ON public.messaging_installations USING btree (provider, "workspaceId");


--
--

CREATE INDEX "messaging_installations_spaceId_userId_idx" ON public.messaging_installations USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX messaging_link_codes_code_key ON public.messaging_link_codes USING btree (code);


--
--

CREATE INDEX "messaging_link_codes_userId_idx" ON public.messaging_link_codes USING btree ("userId");


--
--

CREATE INDEX "messaging_outbound_claimedAt_idx" ON public.messaging_outbound USING btree ("claimedAt");


--
--

CREATE UNIQUE INDEX "messaging_outbound_idempotencyKey_key" ON public.messaging_outbound USING btree ("idempotencyKey");


--
--

CREATE INDEX "messaging_outbound_identityId_createdAt_idx" ON public.messaging_outbound USING btree ("identityId", "createdAt");


--
--

CREATE INDEX "messaging_outbound_provider_providerHandle_idx" ON public.messaging_outbound USING btree (provider, "providerHandle");


--
--

CREATE INDEX "messaging_outbound_status_updatedAt_idx" ON public.messaging_outbound USING btree (status, "updatedAt");


--
--

CREATE INDEX "messaging_outbound_threadId_createdAt_idx" ON public.messaging_outbound USING btree ("threadId", "createdAt");


--
--

CREATE UNIQUE INDEX "model_credit_entries_callId_key" ON public.model_credit_entries USING btree ("callId");


--
--

CREATE INDEX "model_credit_entries_organizationId_createdAt_idx" ON public.model_credit_entries USING btree ("organizationId", "createdAt");


--
--

CREATE INDEX model_credit_entries_purchases_idx ON public.model_credit_entries USING btree ("organizationId", "createdAt", id) WHERE (source ~~ 'purchase:%'::text);


--
--

CREATE INDEX "model_credit_entries_reconciliationState_nextReconcileAt_idx" ON public.model_credit_entries USING btree ("reconciliationState", "nextReconcileAt");


--
--

CREATE INDEX model_credit_entries_released_idx ON public.model_credit_entries USING btree ("organizationId") WHERE ("fundedMicros" > GREATEST((- "amountMicros"), (0)::bigint));


--
--

CREATE INDEX model_credit_entries_unallocated_idx ON public.model_credit_entries USING btree ("organizationId", "createdAt", id) WHERE ((allocations IS NULL) AND ("amountMicros" < 0));


--
--

CREATE INDEX model_credit_lots_available_idx ON public.model_credit_lots USING btree ("organizationId", "expiresAt", "createdAt", id) WHERE ("availableMicros" > 0);


--
--

CREATE INDEX model_credit_lots_due_idx ON public.model_credit_lots USING btree ("expiresAt", "organizationId") WHERE (("availableMicros" > 0) AND ("expiresAt" IS NOT NULL));


--
--

CREATE INDEX "model_credit_lots_organizationId_expiresAt_idx" ON public.model_credit_lots USING btree ("organizationId", "expiresAt");


--
--

CREATE INDEX "model_oauth_sessions_createdAt_idx" ON public.model_oauth_sessions USING btree ("createdAt");


--
--

CREATE INDEX model_oauth_sessions_scope_idx ON public.model_oauth_sessions USING btree (scope);


--
--

CREATE INDEX "model_oauth_sessions_userId_provider_idx" ON public.model_oauth_sessions USING btree ("userId", provider);


--
--

CREATE INDEX "native_calendar_requests_expiresAt_idx" ON public.native_calendar_requests USING btree ("expiresAt");


--
--

CREATE INDEX "native_calendar_requests_runId_idx" ON public.native_calendar_requests USING btree ("runId");


--
--

CREATE INDEX "native_calendar_requests_sessionId_status_expiresAt_idx" ON public.native_calendar_requests USING btree ("sessionId", status, "expiresAt");


--
--

CREATE INDEX "native_calendar_requests_userId_idx" ON public.native_calendar_requests USING btree ("userId");


--
--

CREATE UNIQUE INDEX "notification_preferences_spaceId_userId_key" ON public.notification_preferences USING btree ("spaceId", "userId");


--
--

CREATE INDEX "oauthAccessToken_authorizationCodeId_idx" ON public."oauthAccessToken" USING btree ("authorizationCodeId");


--
--

CREATE INDEX "oauthAccessToken_clientId_idx" ON public."oauthAccessToken" USING btree ("clientId");


--
--

CREATE INDEX "oauthAccessToken_refreshId_idx" ON public."oauthAccessToken" USING btree ("refreshId");


--
--

CREATE INDEX "oauthAccessToken_sessionId_idx" ON public."oauthAccessToken" USING btree ("sessionId");


--
--

CREATE UNIQUE INDEX "oauthAccessToken_token_key" ON public."oauthAccessToken" USING btree (token);


--
--

CREATE INDEX "oauthAccessToken_userId_idx" ON public."oauthAccessToken" USING btree ("userId");


--
--

CREATE INDEX "oauthClientResource_clientId_idx" ON public."oauthClientResource" USING btree ("clientId");


--
--

CREATE UNIQUE INDEX "oauthClientResource_clientId_resourceId_key" ON public."oauthClientResource" USING btree ("clientId", "resourceId");


--
--

CREATE INDEX "oauthClientResource_resourceId_idx" ON public."oauthClientResource" USING btree ("resourceId");


--
--

CREATE UNIQUE INDEX "oauthClient_clientId_key" ON public."oauthClient" USING btree ("clientId");


--
--

CREATE INDEX "oauthClient_createdAt_idx" ON public."oauthClient" USING btree ("createdAt");


--
--

CREATE INDEX "oauthClient_userId_idx" ON public."oauthClient" USING btree ("userId");


--
--

CREATE INDEX "oauthConsent_clientId_idx" ON public."oauthConsent" USING btree ("clientId");


--
--

CREATE INDEX "oauthConsent_clientId_userId_idx" ON public."oauthConsent" USING btree ("clientId", "userId");


--
--

CREATE INDEX "oauthConsent_userId_idx" ON public."oauthConsent" USING btree ("userId");


--
--

CREATE INDEX "oauthRefreshToken_authorizationCodeId_idx" ON public."oauthRefreshToken" USING btree ("authorizationCodeId");


--
--

CREATE INDEX "oauthRefreshToken_clientId_idx" ON public."oauthRefreshToken" USING btree ("clientId");


--
--

CREATE INDEX "oauthRefreshToken_sessionId_idx" ON public."oauthRefreshToken" USING btree ("sessionId");


--
--

CREATE UNIQUE INDEX "oauthRefreshToken_token_key" ON public."oauthRefreshToken" USING btree (token);


--
--

CREATE INDEX "oauthRefreshToken_userId_idx" ON public."oauthRefreshToken" USING btree ("userId");


--
--

CREATE UNIQUE INDEX "oauthResource_identifier_key" ON public."oauthResource" USING btree (identifier);


--
--

CREATE INDEX "organization_login_grants_botId_idx" ON public.organization_login_grants USING btree ("botId");


--
--

CREATE INDEX "organization_logins_organizationId_idx" ON public.organization_logins USING btree ("organizationId");


--
--

CREATE INDEX "organization_model_connections_organizationId_createdAt_idx" ON public.organization_model_connections USING btree ("organizationId", "createdAt");


--
--

CREATE UNIQUE INDEX organization_slug_key ON public.organization USING btree (slug);


--
--

CREATE INDEX "page_apps_pageId_idx" ON public.page_apps USING btree ("pageId");


--
--

CREATE INDEX "page_apps_sessionId_idx" ON public.page_apps USING btree ("sessionId");


--
--

CREATE UNIQUE INDEX "page_apps_tokenHash_key" ON public.page_apps USING btree ("tokenHash");


--
--

CREATE INDEX "page_apps_userId_idx" ON public.page_apps USING btree ("userId");


--
--

CREATE INDEX "page_comments_pageId_createdAt_id_idx" ON public.page_comments USING btree ("pageId", "createdAt", id);


--
--

CREATE UNIQUE INDEX "page_grants_pageId_recipientEmail_key" ON public.page_grants USING btree ("pageId", "recipientEmail");


--
--

CREATE INDEX "page_grants_userId_pageId_idx" ON public.page_grants USING btree ("userId", "pageId");


--
--

CREATE UNIQUE INDEX "page_images_pageId_hash_key" ON public.page_images USING btree ("pageId", hash);


--
--

CREATE UNIQUE INDEX "page_reader_states_pageId_userId_key" ON public.page_reader_states USING btree ("pageId", "userId");


--
--

CREATE INDEX "page_reader_states_userId_idx" ON public.page_reader_states USING btree ("userId");


--
--

CREATE INDEX "page_revision_requests_commentId_createdAt_idx" ON public.page_revision_requests USING btree ("commentId", "createdAt");


--
--

CREATE INDEX "page_revision_requests_grantId_idx" ON public.page_revision_requests USING btree ("grantId");


--
--

CREATE UNIQUE INDEX "page_revision_requests_retryOf_key" ON public.page_revision_requests USING btree ("retryOf");


--
--

CREATE UNIQUE INDEX "page_versions_pageId_version_key" ON public.page_versions USING btree ("pageId", version);


--
--

CREATE INDEX "pages_botId_idx" ON public.pages USING btree ("botId");


--
--

CREATE INDEX "pages_groupId_idx" ON public.pages USING btree ("groupId");


--
--

CREATE UNIQUE INDEX "pages_shareSecretId_key" ON public.pages USING btree ("shareSecretId");


--
--

CREATE UNIQUE INDEX "pages_shareTokenHash_key" ON public.pages USING btree ("shareTokenHash");


--
--

CREATE INDEX "pages_spaceId_userId_updatedAt_idx" ON public.pages USING btree ("spaceId", "userId", "updatedAt");


--
--

CREATE INDEX "partner_sales_customerId_idx" ON public.partner_sales USING btree ("customerId");


--
--

CREATE UNIQUE INDEX "passkey_credentialID_key" ON public.passkey USING btree ("credentialID");


--
--

CREATE INDEX "passkey_userId_idx" ON public.passkey USING btree ("userId");


--
--

CREATE UNIQUE INDEX "payment_wallets_userId_key" ON public.payment_wallets USING btree ("userId");


--
--

CREATE UNIQUE INDEX "payments_operationKey_key" ON public.payments USING btree ("operationKey");


--
--

CREATE INDEX "payments_userId_createdAt_idx" ON public.payments USING btree ("userId", "createdAt");


--
--

CREATE UNIQUE INDEX "phone_calls_provider_externalId_key" ON public.phone_calls USING btree (provider, "externalId");


--
--

CREATE INDEX phone_calls_status_idx ON public.phone_calls USING btree (status);


--
--

CREATE INDEX "phone_calls_threadId_idx" ON public.phone_calls USING btree ("threadId");


--
--

CREATE INDEX "phone_calls_userId_createdAt_idx" ON public.phone_calls USING btree ("userId", "createdAt");


--
--

CREATE UNIQUE INDEX "phone_lines_provider_externalId_key" ON public.phone_lines USING btree (provider, "externalId");


--
--

CREATE INDEX "phone_lines_spaceId_idx" ON public.phone_lines USING btree ("spaceId");


--
--

CREATE UNIQUE INDEX "phone_lines_userId_provider_key" ON public.phone_lines USING btree ("userId", provider);


--
--

CREATE INDEX plugin_submissions_claim_status_idx ON public.plugin_submissions USING btree (claim, status);


--
--

CREATE UNIQUE INDEX "plugin_submissions_confirmToken_key" ON public.plugin_submissions USING btree ("confirmToken");


--
--

CREATE INDEX plugin_submissions_email_idx ON public.plugin_submissions USING btree (email);


--
--

CREATE INDEX plugin_submissions_endpoint_idx ON public.plugin_submissions USING btree (endpoint);


--
--

CREATE INDEX "plugin_submissions_pageSubmissionId_idx" ON public.plugin_submissions USING btree ("pageSubmissionId");


--
--

CREATE INDEX plugin_submissions_source_idx ON public.plugin_submissions USING btree (source);


--
--

CREATE INDEX "plugin_submissions_status_createdAt_idx" ON public.plugin_submissions USING btree (status, "createdAt");


--
--

CREATE INDEX "purchases_nextPollAt_idx" ON public.purchases USING btree ("nextPollAt");


--
--

CREATE UNIQUE INDEX "purchases_operationKey_key" ON public.purchases USING btree ("operationKey");


--
--

CREATE INDEX "purchases_spaceId_userId_createdAt_idx" ON public.purchases USING btree ("spaceId", "userId", "createdAt");


--
--

CREATE INDEX "push_registrations_sessionId_idx" ON public.push_registrations USING btree ("sessionId");


--
--

CREATE UNIQUE INDEX "rateLimit_key_key" ON public."rateLimit" USING btree (key);


--
--

CREATE UNIQUE INDEX "referral_codes_organizationId_key" ON public.referral_codes USING btree ("organizationId");


--
--

CREATE UNIQUE INDEX "referrals_cardFingerprint_key" ON public.referrals USING btree ("cardFingerprint");


--
--

CREATE INDEX "referrals_referrerOrganizationId_idx" ON public.referrals USING btree ("referrerOrganizationId");


--
--

CREATE INDEX "routine_items_decidedAt_id_idx" ON public.routine_items USING btree ("decidedAt", id);


--
--

CREATE INDEX "routine_items_routineId_decidedAt_id_idx" ON public.routine_items USING btree ("routineId", "decidedAt" DESC, id);


--
--

CREATE INDEX "routines_active_nextRunAt_idx" ON public.routines USING btree (active, "nextRunAt");


--
--

CREATE INDEX routines_ends_at_idx ON public.routines USING btree ("endsAt") WHERE ("endsAt" IS NOT NULL);


--
--

CREATE INDEX "routines_spaceId_botId_idx" ON public.routines USING btree ("spaceId", "botId");


--
--

CREATE INDEX "routines_spaceId_botId_memberUserId_idx" ON public.routines USING btree ("spaceId", "botId", "memberUserId");


--
--

CREATE INDEX "runs_botId_createdAt_idx" ON public.runs USING btree ("botId", "createdAt");


--
--

CREATE INDEX "runs_botId_leaseFence_idx" ON public.runs USING btree ("botId", "leaseFence");


--
--

CREATE INDEX runs_bot_outcome_pending_idx ON public.runs USING btree ("updatedAt", id) WHERE ((trigger = 'bot_message'::text) AND ("botOutcomeReturnedAt" IS NULL));


--
--

CREATE INDEX runs_helper_outcome_pending_idx ON public.runs USING btree ("updatedAt", id) WHERE ((trigger = 'helper'::text) AND ("botOutcomeReturnedAt" IS NULL) AND (status = ANY (ARRAY['completed'::text, 'failed'::text, 'cancelled'::text])));


--
--

CREATE INDEX runs_recent_activity_idx ON public.runs USING btree ("spaceId", "userId", "completedAt" DESC, "updatedAt" DESC, id DESC) WHERE ((status = ANY (ARRAY['completed'::text, 'failed'::text, 'cancelled'::text])) AND (trigger <> 'tickets'::text));


--
--

CREATE UNIQUE INDEX "runs_retryOfRunId_key" ON public.runs USING btree ("retryOfRunId");


--
--

CREATE INDEX "runs_routineId_createdAt_idx" ON public.runs USING btree ("routineId", "createdAt");


--
--

CREATE INDEX "runs_sourceMessageId_idx" ON public.runs USING btree ("sourceMessageId");


--
--

CREATE INDEX "runs_spaceId_botId_idx" ON public.runs USING btree ("spaceId", "botId");


--
--

CREATE UNIQUE INDEX "runs_spaceId_clientNonce_key" ON public.runs USING btree ("spaceId", "clientNonce");


--
--

CREATE INDEX "runs_status_leaseExpiresAt_idx" ON public.runs USING btree (status, "leaseExpiresAt");


--
--

CREATE INDEX "runs_status_updatedAt_id_idx" ON public.runs USING btree (status, "updatedAt", id);


--
--

CREATE INDEX "runs_status_wakeAt_idx" ON public.runs USING btree (status, "wakeAt");


--
--

CREATE INDEX "runs_taskId_idx" ON public.runs USING btree ("taskId");


--
--

CREATE INDEX "runs_threadId_createdAt_id_idx" ON public.runs USING btree ("threadId", "createdAt", id);


--
--

CREATE INDEX "runs_threadId_status_createdAt_idx" ON public.runs USING btree ("threadId", status, "createdAt");


--
--

CREATE INDEX "runs_userId_status_createdAt_idx" ON public.runs USING btree ("userId", status, "createdAt");


--
--

CREATE INDEX "scim_connection_bindings_connectionId_idx" ON public.scim_connection_bindings USING btree ("connectionId");


--
--

CREATE UNIQUE INDEX "scim_connection_bindings_connectionKey_key" ON public.scim_connection_bindings USING btree ("connectionKey");


--
--

CREATE INDEX "scim_group_members_connectionId_idx" ON public.scim_group_members USING btree ("connectionId");


--
--

CREATE INDEX "scim_group_members_groupId_idx" ON public.scim_group_members USING btree ("groupId");


--
--

CREATE UNIQUE INDEX "scim_group_members_membershipKey_key" ON public.scim_group_members USING btree ("membershipKey");


--
--

CREATE INDEX "scim_group_members_scimUserId_idx" ON public.scim_group_members USING btree ("scimUserId");


--
--

CREATE INDEX "scim_groups_connectionId_idx" ON public.scim_groups USING btree ("connectionId");


--
--

CREATE UNIQUE INDEX "scim_groups_displayNameKey_key" ON public.scim_groups USING btree ("displayNameKey");


--
--

CREATE UNIQUE INDEX "scim_groups_externalIdKey_key" ON public.scim_groups USING btree ("externalIdKey");


--
--

CREATE UNIQUE INDEX "scim_groups_orderKey_key" ON public.scim_groups USING btree ("orderKey");


--
--

CREATE INDEX "scim_groups_provisioningDomainId_idx" ON public.scim_groups USING btree ("provisioningDomainId");


--
--

CREATE INDEX "scim_identity_tombstones_connectionId_idx" ON public.scim_identity_tombstones USING btree ("connectionId");


--
--

CREATE UNIQUE INDEX "scim_identity_tombstones_externalIdKey_key" ON public.scim_identity_tombstones USING btree ("externalIdKey");


--
--

CREATE INDEX "scim_identity_tombstones_provisioningDomainId_idx" ON public.scim_identity_tombstones USING btree ("provisioningDomainId");


--
--

CREATE INDEX "scim_identity_tombstones_userId_idx" ON public.scim_identity_tombstones USING btree ("userId");


--
--

CREATE INDEX "scim_projection_grants_connectionId_idx" ON public.scim_projection_grants USING btree ("connectionId");


--
--

CREATE UNIQUE INDEX "scim_projection_grants_grantKey_key" ON public.scim_projection_grants USING btree ("grantKey");


--
--

CREATE INDEX "scim_projection_grants_provisioningDomainId_idx" ON public.scim_projection_grants USING btree ("provisioningDomainId");


--
--

CREATE INDEX "scim_projection_grants_scimUserId_idx" ON public.scim_projection_grants USING btree ("scimUserId");


--
--

CREATE INDEX "scim_projection_grants_userId_idx" ON public.scim_projection_grants USING btree ("userId");


--
--

CREATE INDEX "scim_subjects_profileSourceId_idx" ON public.scim_subjects USING btree ("profileSourceId");


--
--

CREATE UNIQUE INDEX "scim_subjects_userId_key" ON public.scim_subjects USING btree ("userId");


--
--

CREATE INDEX "scim_users_connectionId_idx" ON public.scim_users USING btree ("connectionId");


--
--

CREATE UNIQUE INDEX "scim_users_connectionUserKey_key" ON public.scim_users USING btree ("connectionUserKey");


--
--

CREATE UNIQUE INDEX "scim_users_externalIdKey_key" ON public.scim_users USING btree ("externalIdKey");


--
--

CREATE UNIQUE INDEX "scim_users_orderKey_key" ON public.scim_users USING btree ("orderKey");


--
--

CREATE INDEX "scim_users_provisioningDomainId_idx" ON public.scim_users USING btree ("provisioningDomainId");


--
--

CREATE INDEX "scim_users_userId_idx" ON public.scim_users USING btree ("userId");


--
--

CREATE UNIQUE INDEX "scim_users_userNameKey_key" ON public.scim_users USING btree ("userNameKey");


--
--

CREATE INDEX "scratchpad_items_botId_status_updatedAt_id_idx" ON public.scratchpad_items USING btree ("botId", status, "updatedAt", id);


--
--

CREATE INDEX "scratchpad_items_spaceId_botId_memberUserId_status_idx" ON public.scratchpad_items USING btree ("spaceId", "botId", "memberUserId", status);


--
--

CREATE INDEX "scratchpad_items_spaceId_botId_status_idx" ON public.scratchpad_items USING btree ("spaceId", "botId", status);


--
--

CREATE INDEX "scratchpad_items_spaceId_botId_updatedAt_idx" ON public.scratchpad_items USING btree ("spaceId", "botId", "updatedAt");


--
--

CREATE INDEX "secrets_organizationId_idx" ON public.secrets USING btree ("organizationId");


--
--

CREATE INDEX "secrets_userId_spaceId_idx" ON public.secrets USING btree ("userId", "spaceId");


--
--

CREATE INDEX "security_events_createdAt_idx" ON public.security_events USING btree ("createdAt");


--
--

CREATE INDEX "security_events_ip_createdAt_idx" ON public.security_events USING btree (ip, "createdAt");


--
--

CREATE INDEX "security_events_type_createdAt_idx" ON public.security_events USING btree (type, "createdAt");


--
--

CREATE INDEX "security_events_userId_createdAt_idx" ON public.security_events USING btree ("userId", "createdAt");


--
--

CREATE UNIQUE INDEX session_token_key ON public.session USING btree (token);


--
--

CREATE INDEX "session_userId_idx" ON public.session USING btree ("userId");


--
--

CREATE INDEX "sidebar_pins_spaceId_userId_position_idx" ON public.sidebar_pins USING btree ("spaceId", "userId", "position");


--
--

CREATE UNIQUE INDEX "sidebar_pins_userId_collectionId_key" ON public.sidebar_pins USING btree ("userId", "collectionId");


--
--

CREATE UNIQUE INDEX "sidebar_pins_userId_pageId_key" ON public.sidebar_pins USING btree ("userId", "pageId");


--
--

CREATE INDEX "space_invites_spaceId_createdAt_idx" ON public.space_invites USING btree ("spaceId", "createdAt");


--
--

CREATE UNIQUE INDEX "space_invites_tokenHash_key" ON public.space_invites USING btree ("tokenHash");


--
--

CREATE INDEX "space_keys_masterKeyId_id_idx" ON public.space_keys USING btree ("masterKeyId", id);


--
--

CREATE INDEX "space_keys_masterKeyId_idx" ON public.space_keys USING btree ("masterKeyId");


--
--

CREATE UNIQUE INDEX "space_keys_spaceId_version_key" ON public.space_keys USING btree ("spaceId", version);


--
--

CREATE INDEX "space_members_organizationId_userId_idx" ON public.space_members USING btree ("organizationId", "userId");


--
--

CREATE UNIQUE INDEX "space_members_spaceId_userId_key" ON public.space_members USING btree ("spaceId", "userId");


--
--

CREATE INDEX "space_members_userId_createdAt_idx" ON public.space_members USING btree ("userId", "createdAt");


--
--

CREATE UNIQUE INDEX "space_memory_configs_secretId_key" ON public.space_memory_configs USING btree ("secretId");


--
--

CREATE UNIQUE INDEX "space_memory_configs_spaceId_key" ON public.space_memory_configs USING btree ("spaceId");


--
--

CREATE INDEX "space_model_preferences_credentialId_idx" ON public.space_model_preferences USING btree ("credentialId");


--
--

CREATE UNIQUE INDEX "space_model_preferences_spaceId_userId_credentialId_key" ON public.space_model_preferences USING btree ("spaceId", "userId", "credentialId");


--
--

CREATE INDEX "space_model_role_choices_credentialId_userId_idx" ON public.space_model_role_choices USING btree ("credentialId", "userId");


--
--

CREATE UNIQUE INDEX space_model_role_choices_model_connection_key ON public.space_model_role_choices USING btree ("spaceId", "userId", role, provider, "modelId", "credentialId", "creditOfferingId") NULLS NOT DISTINCT;


--
--

CREATE INDEX "space_voice_preferences_credentialId_idx" ON public.space_voice_preferences USING btree ("credentialId");


--
--

CREATE UNIQUE INDEX space_voice_preferences_default_key ON public.space_voice_preferences USING btree ("spaceId", "userId") WHERE "isDefault";


--
--

CREATE UNIQUE INDEX "space_voice_preferences_spaceId_userId_credentialId_key" ON public.space_voice_preferences USING btree ("spaceId", "userId", "credentialId");


--
--

CREATE INDEX "space_voice_preferences_spaceId_userId_isDefault_updatedAt_idx" ON public.space_voice_preferences USING btree ("spaceId", "userId", "isDefault", "updatedAt");


--
--

CREATE INDEX "spaces_createdByUserId_idx" ON public.spaces USING btree ("createdByUserId");


--
--

CREATE UNIQUE INDEX "spaces_id_organizationId_key" ON public.spaces USING btree (id, "organizationId");


--
--

CREATE INDEX "spaces_organizationId_createdAt_idx" ON public.spaces USING btree ("organizationId", "createdAt");


--
--

CREATE UNIQUE INDEX "spaces_organizationId_default_key" ON public.spaces USING btree ("organizationId") WHERE "isDefault";


--
--

CREATE INDEX speech_costs_account ON public.speech_costs USING btree ("userId", "createdAt");


--
--

CREATE INDEX speech_costs_organization ON public.speech_costs USING btree ("organizationId", "createdAt");


--
--

CREATE INDEX speech_costs_reconcile ON public.speech_costs USING btree (state, "createdAt");


--
--

CREATE INDEX speech_costs_space ON public.speech_costs USING btree ("spaceId", "createdAt");


--
--

CREATE INDEX "steering_messages_botId_runId_createdAt_idx" ON public.steering_messages USING btree ("botId", "runId", "createdAt");


--
--

CREATE UNIQUE INDEX "steering_messages_messageId_botId_key" ON public.steering_messages USING btree ("messageId", "botId");


--
--

CREATE INDEX "steering_messages_runId_idx" ON public.steering_messages USING btree ("runId");


--
--

CREATE INDEX "task_callbacks_spaceId_userId_idx" ON public.task_callbacks USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX "task_callbacks_taskId_key" ON public.task_callbacks USING btree ("taskId");


--
--

CREATE INDEX "tasks_spaceId_botId_idx" ON public.tasks USING btree ("spaceId", "botId");


--
--

CREATE UNIQUE INDEX taught_skills_bot_member_recording_key ON public.taught_skills USING btree ("botId", COALESCE("memberUserId", ''::text)) WHERE (status = 'recording'::text);


--
--

CREATE INDEX "taught_skills_spaceId_botId_idx" ON public.taught_skills USING btree ("spaceId", "botId");


--
--

CREATE INDEX "taught_skills_spaceId_botId_status_idx" ON public.taught_skills USING btree ("spaceId", "botId", status);


--
--

CREATE INDEX "thread_reads_spaceId_userId_idx" ON public.thread_reads USING btree ("spaceId", "userId");


--
--

CREATE UNIQUE INDEX "threads_botId_key" ON public.threads USING btree ("botId");


--
--

CREATE UNIQUE INDEX "threads_externalConversationId_key" ON public.threads USING btree ("externalConversationId");


--
--

CREATE UNIQUE INDEX "threads_groupId_key" ON public.threads USING btree ("groupId");


--
--

CREATE INDEX "threads_helperBotId_idx" ON public.threads USING btree ("helperBotId");


--
--

CREATE UNIQUE INDEX "threads_memberBotId_memberUserId_key" ON public.threads USING btree ("memberBotId", "memberUserId");


--
--

CREATE INDEX "threads_spaceId_idx" ON public.threads USING btree ("spaceId");


--
--

CREATE INDEX "threads_spaceId_memberUserId_idx" ON public.threads USING btree ("spaceId", "memberUserId");


--
--

CREATE INDEX "threads_spaceId_userId_idx" ON public.threads USING btree ("spaceId", "userId");


--
--

CREATE INDEX "ticket_comments_ticketId_createdAt_idx" ON public.ticket_comments USING btree ("ticketId", "createdAt");


--
--

CREATE UNIQUE INDEX "tickets_boardId_number_key" ON public.tickets USING btree ("boardId", number);


--
--

CREATE INDEX "tickets_boardId_status_idx" ON public.tickets USING btree ("boardId", status);


--
--

CREATE INDEX "tickets_spaceId_status_idx" ON public.tickets USING btree ("spaceId", status);


--
--

CREATE UNIQUE INDEX "trusted_link_sites_userId_site_key" ON public.trusted_link_sites USING btree ("userId", site);


--
--

CREATE UNIQUE INDEX "usage_records_callId_key" ON public.usage_records USING btree ("callId");


--
--

CREATE INDEX "usage_records_spaceId_userId_createdAt_covering_idx" ON public.usage_records USING btree ("spaceId", "userId", "createdAt") INCLUDE ("fundingSource", "operationKind", provider, model, "botId", "runId", "parentRunId", "inputTokens", "outputTokens", "totalTokens", "cacheReadTokens", "costUsd");


--
--

CREATE UNIQUE INDEX "user_action_approval_rules_userId_effect_matchKind_matchValue_k" ON public.user_action_approval_rules USING btree ("userId", effect, "matchKind", "matchValue");


--
--

CREATE UNIQUE INDEX "user_device_connections_connectionId_key" ON public.user_device_connections USING btree ("connectionId");


--
--

CREATE INDEX "user_device_connections_heartbeatAt_idx" ON public.user_device_connections USING btree ("heartbeatAt");


--
--

CREATE UNIQUE INDEX "user_devices_tokenHash_key" ON public.user_devices USING btree ("tokenHash");


--
--

CREATE INDEX "user_devices_userId_revokedAt_idx" ON public.user_devices USING btree ("userId", "revokedAt");


--
--

CREATE UNIQUE INDEX user_email_key ON public."user" USING btree (email);


--
--

CREATE UNIQUE INDEX "user_model_credentials_id_userId_key" ON public.user_model_credentials USING btree (id, "userId");


--
--

CREATE INDEX "user_model_credentials_userId_provider_updatedAt_idx" ON public.user_model_credentials USING btree ("userId", provider, "updatedAt");


--
--

CREATE INDEX "user_model_role_choices_credentialId_userId_idx" ON public.user_model_role_choices USING btree ("credentialId", "userId");


--
--

CREATE UNIQUE INDEX user_model_role_choices_model_connection_key ON public.user_model_role_choices USING btree ("userId", role, provider, "modelId", "credentialId", "creditOfferingId") NULLS NOT DISTINCT;


--
--

CREATE UNIQUE INDEX "user_voice_credentials_id_userId_key" ON public.user_voice_credentials USING btree (id, "userId");


--
--

CREATE INDEX "user_voice_credentials_userId_provider_updatedAt_idx" ON public.user_voice_credentials USING btree ("userId", provider, "updatedAt");


--
--

CREATE UNIQUE INDEX user_voice_preferences_default_key ON public.user_voice_preferences USING btree ("userId") WHERE "isDefault";


--
--

CREATE UNIQUE INDEX "vault_credential_bots_credentialId_botId_key" ON public.vault_credential_bots USING btree ("credentialId", "botId");


--
--

CREATE INDEX "vault_credential_bots_userId_spaceId_botId_idx" ON public.vault_credential_bots USING btree ("userId", "spaceId", "botId");


--
--

CREATE UNIQUE INDEX "vault_credential_limits_credentialId_spaceId_key" ON public.vault_credential_limits USING btree ("credentialId", "spaceId");


--
--

CREATE INDEX "vault_credential_limits_userId_spaceId_idx" ON public.vault_credential_limits USING btree ("userId", "spaceId");


--
--

CREATE INDEX "vault_credentials_spaceId_idx" ON public.vault_credentials USING btree ("spaceId");


--
--

CREATE UNIQUE INDEX "vault_credentials_userId_spaceId_name_key" ON public.vault_credentials USING btree ("userId", "spaceId", name) NULLS NOT DISTINCT;


--
--

CREATE INDEX verification_identifier_idx ON public.verification USING btree (identifier);


--
--

CREATE INDEX "work_activity_start_tokens_sessionId_idx" ON public.work_activity_start_tokens USING btree ("sessionId");


--
--

CREATE INDEX "work_activity_start_tokens_userId_idx" ON public.work_activity_start_tokens USING btree ("userId");


--
--

CREATE INDEX "work_activity_tokens_sessionId_idx" ON public.work_activity_tokens USING btree ("sessionId");


--
--

CREATE INDEX "work_activity_tokens_userId_idx" ON public.work_activity_tokens USING btree ("userId");


--
--

CREATE TRIGGER audit_events_no_update BEFORE UPDATE ON public.audit_events FOR EACH ROW EXECUTE FUNCTION public.audit_events_append_only();


--
--

CREATE TRIGGER billing_audit_no_mutation BEFORE DELETE OR UPDATE OR TRUNCATE ON public.billing_audit_events FOR EACH STATEMENT EXECUTE FUNCTION public.billing_audit_immutable();


--
--

CREATE TRIGGER bots_computer_change_signal AFTER UPDATE ON public.bots FOR EACH ROW WHEN (((old."computerSwitching" AND (NOT new."computerSwitching")) OR (old."computerId" IS DISTINCT FROM new."computerId") OR ((old."archivedAt" IS NULL) AND (new."archivedAt" IS NOT NULL)))) EXECUTE FUNCTION public.signal_bot_computer_change();


--
--

CREATE TRIGGER computer_execution_leases_delete_signal AFTER DELETE ON public.computer_execution_leases FOR EACH ROW EXECUTE FUNCTION public.signal_computer_lease_released();


--
--

CREATE TRIGGER computer_execution_leases_release_signal AFTER UPDATE ON public.computer_execution_leases FOR EACH ROW WHEN ((new."expiresAt" < old."expiresAt")) EXECUTE FUNCTION public.signal_computer_lease_released();


--
--

CREATE TRIGGER computers_maintenance_end_signal AFTER UPDATE ON public.computers FOR EACH ROW WHEN (((old."maintenanceId" IS NOT NULL) AND (new."maintenanceId" IS NULL))) EXECUTE FUNCTION public.signal_computer_maintenance_end();


--
--

CREATE TRIGGER credit_audit_account_closed BEFORE DELETE ON public.model_credit_accounts FOR EACH ROW EXECUTE FUNCTION public.billing_audit_account_closed();


--
--

CREATE TRIGGER credit_audit_revision BEFORE UPDATE ON public.model_credit_entries FOR EACH ROW EXECUTE FUNCTION public.billing_audit_revision();


--
--

CREATE TRIGGER credit_audit_write AFTER INSERT OR UPDATE ON public.model_credit_entries FOR EACH ROW EXECUTE FUNCTION public.billing_audit_credit();


--
--

CREATE TRIGGER credit_identity_immutable BEFORE UPDATE ON public.model_credit_entries FOR EACH ROW EXECUTE FUNCTION public.billing_credit_identity_immutable();


--
--

CREATE TRIGGER deployment_settings_host_enabled_at BEFORE INSERT OR UPDATE ON public.deployment_settings FOR EACH ROW EXECUTE FUNCTION public.deployment_settings_host_enabled_at();


--
--

CREATE TRIGGER lot_audit_revision BEFORE UPDATE ON public.model_credit_lots FOR EACH ROW EXECUTE FUNCTION public.billing_audit_revision();


--
--

CREATE TRIGGER lot_audit_write AFTER INSERT OR UPDATE ON public.model_credit_lots FOR EACH ROW EXECUTE FUNCTION public.billing_audit_lot();


--
--

CREATE TRIGGER member_default_space_membership AFTER INSERT ON public.member FOR EACH ROW EXECUTE FUNCTION public.ensure_default_space_membership();


--
--

CREATE TRIGGER refuse_runs_in_paused_space BEFORE INSERT ON public.runs FOR EACH ROW EXECUTE FUNCTION public.refuse_runs_in_paused_space();


--
--

CREATE TRIGGER revoke_bot_screens BEFORE UPDATE ON public.bots FOR EACH ROW EXECUTE FUNCTION public.revoke_bot_screens();


--
--

CREATE TRIGGER revoke_computer_screens BEFORE UPDATE ON public.computers FOR EACH ROW EXECUTE FUNCTION public.revoke_computer_screens();


--
--

CREATE TRIGGER routines_clear_computer_prompt_hash BEFORE UPDATE ON public.routines FOR EACH ROW EXECUTE FUNCTION public.clear_routine_computer_prompt_hash();


--
--

CREATE TRIGGER routines_clear_failure_paused BEFORE UPDATE OF active ON public.routines FOR EACH ROW WHEN ((new.active AND (NOT old.active) AND new."failurePaused")) EXECUTE FUNCTION public.clear_routine_failure_paused();


--
--

CREATE TRIGGER routines_clear_items_on_transfer BEFORE UPDATE OF "userId" ON public.routines FOR EACH ROW WHEN ((old."userId" IS DISTINCT FROM new."userId")) EXECUTE FUNCTION public.clear_routine_items_on_transfer();


--
--

CREATE TRIGGER runs_delete_lease_signal AFTER DELETE ON public.runs FOR EACH ROW EXECUTE FUNCTION public.signal_run_lease_change();


--
--

CREATE TRIGGER runs_lease_change_signal AFTER UPDATE ON public.runs FOR EACH ROW WHEN (((old.status IS DISTINCT FROM new.status) OR (old."leaseOwner" IS DISTINCT FROM new."leaseOwner") OR (old."leaseFence" IS DISTINCT FROM new."leaseFence") OR ((new.checkpoint = ANY (ARRAY['takeover'::text, 'takeover-skipped'::text])) AND (old.checkpoint IS DISTINCT FROM new.checkpoint)))) EXECUTE FUNCTION public.signal_run_lease_change();


--
--

CREATE TRIGGER runs_schedule_reply_delivery AFTER UPDATE OF status ON public.runs FOR EACH ROW WHEN (((new.status IS DISTINCT FROM old.status) AND (new.status = ANY (ARRAY['completed'::text, 'failed'::text, 'cancelled'::text])) AND (new.trigger = ANY (ARRAY['messaging'::text, 'bot_message'::text, 'helper_result'::text])))) EXECUTE FUNCTION public.schedule_run_reply_delivery();


--
--

CREATE TRIGGER security_events_no_update BEFORE UPDATE ON public.security_events FOR EACH ROW EXECUTE FUNCTION public.security_events_append_only();


--
--

CREATE TRIGGER shred_space_keys AFTER DELETE ON public.spaces FOR EACH ROW EXECUTE FUNCTION public.shred_space_keys();


--
--

CREATE TRIGGER shred_user_vault_keys AFTER DELETE ON public."user" FOR EACH ROW EXECUTE FUNCTION public.shred_user_vault_keys();


--
--

CREATE TRIGGER space_members_schedule_calendar_disconnect AFTER DELETE ON public.space_members FOR EACH ROW EXECUTE FUNCTION public.schedule_departed_calendar_disconnect();


--
--

CREATE TRIGGER usage_audit_revision BEFORE UPDATE ON public.usage_records FOR EACH ROW EXECUTE FUNCTION public.billing_audit_revision();


--
--

CREATE TRIGGER usage_audit_write AFTER INSERT OR UPDATE ON public.usage_records FOR EACH ROW EXECUTE FUNCTION public.billing_audit_usage();


--
--

CREATE TRIGGER user_devices_delete_clears_routine_computer AFTER DELETE ON public.user_devices FOR EACH ROW WHEN ((old.kind = 'computer'::text)) EXECUTE FUNCTION public.clear_routine_computer_on_device_change();


--
--

CREATE TRIGGER user_devices_pair_clears_routine_computer AFTER INSERT ON public.user_devices FOR EACH ROW WHEN ((new.kind = 'computer'::text)) EXECUTE FUNCTION public.clear_routine_computer_on_device_change();


--
--

CREATE TRIGGER user_devices_revoke_clears_routine_computer AFTER UPDATE OF "revokedAt", kind ON public.user_devices FOR EACH ROW WHEN ((((old.kind = 'computer'::text) AND (old."revokedAt" IS NULL)) IS DISTINCT FROM ((new.kind = 'computer'::text) AND (new."revokedAt" IS NULL)))) EXECUTE FUNCTION public.clear_routine_computer_on_device_change();


--
--

ALTER TABLE ONLY public.access_grants
    ADD CONSTRAINT "access_grants_createdById_fkey" FOREIGN KEY ("createdById") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.account
    ADD CONSTRAINT "account_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.action_approval_rules
    ADD CONSTRAINT "action_approval_rules_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.action_approval_rules
    ADD CONSTRAINT "action_approval_rules_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.action_auto_review_preferences
    ADD CONSTRAINT "action_auto_review_preferences_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.action_auto_review_preferences
    ADD CONSTRAINT "action_auto_review_preferences_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_homes
    ADD CONSTRAINT "agent_homes_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_homes
    ADD CONSTRAINT "agent_homes_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_imports
    ADD CONSTRAINT "agent_imports_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_imports
    ADD CONSTRAINT "agent_imports_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_secrets
    ADD CONSTRAINT "agent_secrets_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_secrets
    ADD CONSTRAINT "agent_secrets_secretId_fkey" FOREIGN KEY ("secretId") REFERENCES public.secrets(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_secrets
    ADD CONSTRAINT "agent_secrets_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_skill_spaces
    ADD CONSTRAINT "agent_skill_spaces_skillId_fkey" FOREIGN KEY ("skillId") REFERENCES public.agent_skills(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_skill_spaces
    ADD CONSTRAINT "agent_skill_spaces_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_skills
    ADD CONSTRAINT "agent_skills_installId_fkey" FOREIGN KEY ("installId") REFERENCES public.capability_installs(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_skills
    ADD CONSTRAINT "agent_skills_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.agent_skills
    ADD CONSTRAINT "agent_skills_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ai_data_consents
    ADD CONSTRAINT "ai_data_consents_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ai_data_consents
    ADD CONSTRAINT "ai_data_consents_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ai_data_consents
    ADD CONSTRAINT "ai_data_consents_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ai_data_declines
    ADD CONSTRAINT "ai_data_declines_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ai_data_declines
    ADD CONSTRAINT "ai_data_declines_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ai_data_declines
    ADD CONSTRAINT "ai_data_declines_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.api_keys
    ADD CONSTRAINT "api_keys_referenceId_fkey" FOREIGN KEY ("referenceId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT "artifacts_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT "artifacts_groupId_fkey" FOREIGN KEY ("groupId") REFERENCES public.chat_groups(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT "artifacts_meetingSessionId_fkey" FOREIGN KEY ("meetingSessionId") REFERENCES public.meeting_sessions(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT "artifacts_rootArtifactId_fkey" FOREIGN KEY ("rootArtifactId") REFERENCES public.artifacts(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.artifacts
    ADD CONSTRAINT "artifacts_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.attempts
    ADD CONSTRAINT "attempts_runId_fkey" FOREIGN KEY ("runId") REFERENCES public.runs(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.billing_accounts
    ADD CONSTRAINT "billing_accounts_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.boards
    ADD CONSTRAINT "boards_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_deletions
    ADD CONSTRAINT "bot_deletions_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_email_addresses
    ADD CONSTRAINT "bot_email_addresses_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.bot_email_message_labels
    ADD CONSTRAINT "bot_email_message_labels_labelId_fkey" FOREIGN KEY ("labelId") REFERENCES public.email_labels(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_email_message_labels
    ADD CONSTRAINT "bot_email_message_labels_messageId_fkey" FOREIGN KEY ("messageId") REFERENCES public.bot_email_messages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_email_messages
    ADD CONSTRAINT "bot_email_messages_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_email_messages
    ADD CONSTRAINT "bot_email_messages_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_email_sends
    ADD CONSTRAINT "bot_email_sends_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_mcp_servers
    ADD CONSTRAINT "bot_mcp_servers_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_mcp_servers
    ADD CONSTRAINT "bot_mcp_servers_serverId_fkey" FOREIGN KEY ("serverId") REFERENCES public.mcp_servers(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_mcp_servers
    ADD CONSTRAINT "bot_mcp_servers_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_secrets
    ADD CONSTRAINT "bot_secrets_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_secrets
    ADD CONSTRAINT "bot_secrets_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_secrets
    ADD CONSTRAINT "bot_secrets_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_sections
    ADD CONSTRAINT "bot_sections_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_sections
    ADD CONSTRAINT "bot_sections_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_template_shares
    ADD CONSTRAINT "bot_template_shares_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bot_template_shares
    ADD CONSTRAINT "bot_template_shares_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.bots
    ADD CONSTRAINT "bots_computerId_fkey" FOREIGN KEY ("computerId") REFERENCES public.computers(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.bots
    ADD CONSTRAINT "bots_modelCredentialId_fkey" FOREIGN KEY ("modelCredentialId") REFERENCES public.user_model_credentials(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.bots
    ADD CONSTRAINT "bots_parentBotId_fkey" FOREIGN KEY ("parentBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.bots
    ADD CONSTRAINT "bots_sectionId_fkey" FOREIGN KEY ("sectionId") REFERENCES public.bot_sections(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.bots
    ADD CONSTRAINT "bots_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.browser_profiles
    ADD CONSTRAINT "browser_profiles_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.browser_profiles
    ADD CONSTRAINT "browser_profiles_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.call_push_devices
    ADD CONSTRAINT "call_push_devices_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.capability_install_spaces
    ADD CONSTRAINT "capability_install_spaces_installId_fkey" FOREIGN KEY ("installId") REFERENCES public.capability_installs(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.capability_install_spaces
    ADD CONSTRAINT "capability_install_spaces_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.capability_installs
    ADD CONSTRAINT "capability_installs_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.capability_installs
    ADD CONSTRAINT "capability_installs_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.chat_group_members
    ADD CONSTRAINT "chat_group_members_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED;


--
--

ALTER TABLE ONLY public.chat_group_members
    ADD CONSTRAINT "chat_group_members_groupId_fkey" FOREIGN KEY ("groupId") REFERENCES public.chat_groups(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.chat_groups
    ADD CONSTRAINT "chat_groups_sectionId_fkey" FOREIGN KEY ("sectionId") REFERENCES public.bot_sections(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.chat_groups
    ADD CONSTRAINT "chat_groups_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_activities
    ADD CONSTRAINT "collection_record_activities_recordId_fkey" FOREIGN KEY ("recordId") REFERENCES public.collection_records(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_activities
    ADD CONSTRAINT "collection_record_activities_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_keys
    ADD CONSTRAINT "collection_record_keys_collectionId_fkey" FOREIGN KEY ("collectionId") REFERENCES public.collections(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_keys
    ADD CONSTRAINT "collection_record_keys_recordId_fkey" FOREIGN KEY ("recordId") REFERENCES public.collection_records(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_keys
    ADD CONSTRAINT "collection_record_keys_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_relations
    ADD CONSTRAINT "collection_record_relations_fromRecordId_fkey" FOREIGN KEY ("fromRecordId") REFERENCES public.collection_records(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_relations
    ADD CONSTRAINT "collection_record_relations_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_record_relations
    ADD CONSTRAINT "collection_record_relations_toRecordId_fkey" FOREIGN KEY ("toRecordId") REFERENCES public.collection_records(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_records
    ADD CONSTRAINT "collection_records_collectionId_fkey" FOREIGN KEY ("collectionId") REFERENCES public.collections(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collection_records
    ADD CONSTRAINT "collection_records_createdByBotId_fkey" FOREIGN KEY ("createdByBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.collection_records
    ADD CONSTRAINT "collection_records_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.collection_records
    ADD CONSTRAINT "collection_records_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.collections
    ADD CONSTRAINT "collections_createdByBotId_fkey" FOREIGN KEY ("createdByBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.collections
    ADD CONSTRAINT "collections_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.collections
    ADD CONSTRAINT "collections_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.computer_allowance_grants
    ADD CONSTRAINT "computer_allowance_grants_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.computer_execution_leases
    ADD CONSTRAINT "computer_execution_leases_computerId_fkey" FOREIGN KEY ("computerId") REFERENCES public.computers(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.computer_home_versions
    ADD CONSTRAINT "computer_home_versions_computerId_fkey" FOREIGN KEY ("computerId") REFERENCES public.computers(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.computer_runs
    ADD CONSTRAINT "computer_runs_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.computer_runs
    ADD CONSTRAINT "computer_runs_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.computer_updates
    ADD CONSTRAINT "computer_updates_computerId_fkey" FOREIGN KEY ("computerId") REFERENCES public.computers(id) ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.computers
    ADD CONSTRAINT "computers_memberBotId_fkey" FOREIGN KEY ("memberBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.computers
    ADD CONSTRAINT "computers_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.connections
    ADD CONSTRAINT "connections_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.connections
    ADD CONSTRAINT "connections_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.device_grants
    ADD CONSTRAINT "device_grants_deviceId_fkey" FOREIGN KEY ("deviceId") REFERENCES public.user_devices(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.device_invocations
    ADD CONSTRAINT "device_invocations_deviceId_fkey" FOREIGN KEY ("deviceId") REFERENCES public.user_devices(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.device_invocations
    ADD CONSTRAINT "device_invocations_effectId_fkey" FOREIGN KEY ("effectId") REFERENCES public.external_effects(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.email_labels
    ADD CONSTRAINT "email_labels_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.email_labels
    ADD CONSTRAINT "email_labels_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.email_sends
    ADD CONSTRAINT "email_sends_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.events
    ADD CONSTRAINT "events_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.events
    ADD CONSTRAINT "events_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.external_conversations
    ADD CONSTRAINT "external_conversations_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.external_conversations
    ADD CONSTRAINT "external_conversations_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.external_effects
    ADD CONSTRAINT "external_effects_runId_fkey" FOREIGN KEY ("runId") REFERENCES public.runs(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.external_effects
    ADD CONSTRAINT "external_effects_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.external_messages
    ADD CONSTRAINT "external_messages_externalConversationId_fkey" FOREIGN KEY ("externalConversationId") REFERENCES public.external_conversations(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.external_messages
    ADD CONSTRAINT "external_messages_runId_fkey" FOREIGN KEY ("runId") REFERENCES public.runs(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.external_messages
    ADD CONSTRAINT "external_messages_threadMessageId_fkey" FOREIGN KEY ("threadMessageId") REFERENCES public.messages(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.feedback_reports
    ADD CONSTRAINT "feedback_reports_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.feedback_reports
    ADD CONSTRAINT "feedback_reports_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.free_byok_tiers
    ADD CONSTRAINT "free_byok_tiers_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.model_credit_accounts("organizationId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.home_deletion_notices
    ADD CONSTRAINT "home_deletion_notices_computerId_fkey" FOREIGN KEY ("computerId") REFERENCES public.computers(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.invitation
    ADD CONSTRAINT "invitation_inviterId_fkey" FOREIGN KEY ("inviterId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.invitation
    ADD CONSTRAINT "invitation_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_oauth_sessions
    ADD CONSTRAINT "mcp_oauth_sessions_serverId_fkey" FOREIGN KEY ("serverId") REFERENCES public.mcp_servers(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_oauth_sessions
    ADD CONSTRAINT "mcp_oauth_sessions_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_server_spaces
    ADD CONSTRAINT "mcp_server_spaces_serverId_fkey" FOREIGN KEY ("serverId") REFERENCES public.mcp_servers(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_server_spaces
    ADD CONSTRAINT "mcp_server_spaces_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT "mcp_servers_accountOfId_fkey" FOREIGN KEY ("accountOfId") REFERENCES public.mcp_servers(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT "mcp_servers_installId_fkey" FOREIGN KEY ("installId") REFERENCES public.capability_installs(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT "mcp_servers_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT "mcp_servers_secretId_fkey" FOREIGN KEY ("secretId") REFERENCES public.secrets(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT "mcp_servers_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.mcp_servers
    ADD CONSTRAINT "mcp_servers_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.media_charges
    ADD CONSTRAINT "media_charges_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_allowance_uses
    ADD CONSTRAINT "meeting_allowance_uses_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_calendar_authorizations
    ADD CONSTRAINT "meeting_calendar_authorizations_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_calendar_authorizations
    ADD CONSTRAINT "meeting_calendar_authorizations_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_calendar_bookings
    ADD CONSTRAINT "meeting_calendar_bookings_connectionId_fkey" FOREIGN KEY ("connectionId") REFERENCES public.meeting_calendar_connections(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_calendar_rules
    ADD CONSTRAINT "meeting_calendar_rules_connectionId_fkey" FOREIGN KEY ("connectionId") REFERENCES public.meeting_calendar_connections(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_sessions
    ADD CONSTRAINT "meeting_sessions_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_sessions
    ADD CONSTRAINT "meeting_sessions_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.meeting_sessions
    ADD CONSTRAINT "meeting_sessions_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.member_memory_documents
    ADD CONSTRAINT "member_memory_documents_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.member_memory_documents
    ADD CONSTRAINT "member_memory_documents_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.member_memory_revisions
    ADD CONSTRAINT "member_memory_revisions_documentId_fkey" FOREIGN KEY ("documentId") REFERENCES public.member_memory_documents(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.member
    ADD CONSTRAINT "member_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.member
    ADD CONSTRAINT "member_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.memory_documents
    ADD CONSTRAINT "memory_documents_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.memory_documents
    ADD CONSTRAINT "memory_documents_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.memory_revisions
    ADD CONSTRAINT "memory_revisions_documentId_fkey" FOREIGN KEY ("documentId") REFERENCES public.memory_documents(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.memory_suggestions
    ADD CONSTRAINT "memory_suggestions_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.memory_suggestions
    ADD CONSTRAINT "memory_suggestions_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messages
    ADD CONSTRAINT "messages_replyToMessageId_fkey" FOREIGN KEY ("replyToMessageId") REFERENCES public.messages(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.messages
    ADD CONSTRAINT "messages_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_channel_members
    ADD CONSTRAINT "messaging_channel_members_channelId_fkey" FOREIGN KEY ("channelId") REFERENCES public.messaging_channels(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_identities
    ADD CONSTRAINT "messaging_identities_installationId_fkey" FOREIGN KEY ("installationId") REFERENCES public.messaging_installations(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_identities
    ADD CONSTRAINT "messaging_identities_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_install_sessions
    ADD CONSTRAINT "messaging_install_sessions_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_install_sessions
    ADD CONSTRAINT "messaging_install_sessions_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_install_sessions
    ADD CONSTRAINT "messaging_install_sessions_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_installations
    ADD CONSTRAINT "messaging_installations_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_installations
    ADD CONSTRAINT "messaging_installations_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.messaging_installations
    ADD CONSTRAINT "messaging_installations_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.model_credit_accounts
    ADD CONSTRAINT "model_credit_accounts_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.model_credit_entries
    ADD CONSTRAINT "model_credit_entries_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.model_credit_accounts("organizationId") ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.model_credit_lots
    ADD CONSTRAINT "model_credit_lots_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.model_credit_accounts("organizationId") ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.model_oauth_sessions
    ADD CONSTRAINT "model_oauth_sessions_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.native_calendar_requests
    ADD CONSTRAINT "native_calendar_requests_runId_fkey" FOREIGN KEY ("runId") REFERENCES public.runs(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.native_calendar_requests
    ADD CONSTRAINT "native_calendar_requests_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.notification_preferences
    ADD CONSTRAINT "notification_preferences_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthAccessToken"
    ADD CONSTRAINT "oauthAccessToken_clientId_fkey" FOREIGN KEY ("clientId") REFERENCES public."oauthClient"("clientId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthAccessToken"
    ADD CONSTRAINT "oauthAccessToken_refreshId_fkey" FOREIGN KEY ("refreshId") REFERENCES public."oauthRefreshToken"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthAccessToken"
    ADD CONSTRAINT "oauthAccessToken_sessionId_fkey" FOREIGN KEY ("sessionId") REFERENCES public.session(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public."oauthAccessToken"
    ADD CONSTRAINT "oauthAccessToken_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthClientResource"
    ADD CONSTRAINT "oauthClientResource_clientId_fkey" FOREIGN KEY ("clientId") REFERENCES public."oauthClient"("clientId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthClientResource"
    ADD CONSTRAINT "oauthClientResource_resourceId_fkey" FOREIGN KEY ("resourceId") REFERENCES public."oauthResource"(identifier) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthClient"
    ADD CONSTRAINT "oauthClient_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthConsent"
    ADD CONSTRAINT "oauthConsent_clientId_fkey" FOREIGN KEY ("clientId") REFERENCES public."oauthClient"("clientId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthConsent"
    ADD CONSTRAINT "oauthConsent_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthRefreshToken"
    ADD CONSTRAINT "oauthRefreshToken_clientId_fkey" FOREIGN KEY ("clientId") REFERENCES public."oauthClient"("clientId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public."oauthRefreshToken"
    ADD CONSTRAINT "oauthRefreshToken_sessionId_fkey" FOREIGN KEY ("sessionId") REFERENCES public.session(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public."oauthRefreshToken"
    ADD CONSTRAINT "oauthRefreshToken_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.organization_login_grants
    ADD CONSTRAINT "organization_login_grants_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.organization_login_grants
    ADD CONSTRAINT "organization_login_grants_loginId_fkey" FOREIGN KEY ("loginId") REFERENCES public.organization_logins(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.organization_logins
    ADD CONSTRAINT "organization_logins_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.organization_model_connections
    ADD CONSTRAINT "organization_model_connections_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_apps
    ADD CONSTRAINT "page_apps_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_apps
    ADD CONSTRAINT "page_apps_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_comments
    ADD CONSTRAINT "page_comments_authorId_fkey" FOREIGN KEY ("authorId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.page_comments
    ADD CONSTRAINT "page_comments_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_grants
    ADD CONSTRAINT "page_grants_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_grants
    ADD CONSTRAINT "page_grants_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.page_images
    ADD CONSTRAINT "page_images_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_reader_states
    ADD CONSTRAINT "page_reader_states_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_reader_states
    ADD CONSTRAINT "page_reader_states_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_revision_requests
    ADD CONSTRAINT "page_revision_requests_commentId_fkey" FOREIGN KEY ("commentId") REFERENCES public.page_comments(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.page_versions
    ADD CONSTRAINT "page_versions_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.pages
    ADD CONSTRAINT "pages_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.pages
    ADD CONSTRAINT "pages_groupId_fkey" FOREIGN KEY ("groupId") REFERENCES public.chat_groups(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.pages
    ADD CONSTRAINT "pages_shareSecretId_fkey" FOREIGN KEY ("shareSecretId") REFERENCES public.secrets(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.pages
    ADD CONSTRAINT "pages_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.pages
    ADD CONSTRAINT "pages_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.passkey
    ADD CONSTRAINT "passkey_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.payment_wallets
    ADD CONSTRAINT "payment_wallets_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.payments
    ADD CONSTRAINT "payments_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.phone_calls
    ADD CONSTRAINT "phone_calls_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.phone_calls
    ADD CONSTRAINT "phone_calls_lineId_fkey" FOREIGN KEY ("lineId") REFERENCES public.phone_lines(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.phone_calls
    ADD CONSTRAINT "phone_calls_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.phone_calls
    ADD CONSTRAINT "phone_calls_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.phone_calls
    ADD CONSTRAINT "phone_calls_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.phone_lines
    ADD CONSTRAINT "phone_lines_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.phone_lines
    ADD CONSTRAINT "phone_lines_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.plugin_submissions
    ADD CONSTRAINT "plugin_submissions_pageSubmissionId_fkey" FOREIGN KEY ("pageSubmissionId") REFERENCES public.plugin_submissions(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.pruned_message_nonces
    ADD CONSTRAINT "pruned_message_nonces_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT "purchases_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.push_registrations
    ADD CONSTRAINT "push_registrations_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.referral_codes
    ADD CONSTRAINT "referral_codes_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.referrals
    ADD CONSTRAINT "referrals_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.referrals
    ADD CONSTRAINT "referrals_referrerOrganizationId_fkey" FOREIGN KEY ("referrerOrganizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.routine_items
    ADD CONSTRAINT "routine_items_routineId_fkey" FOREIGN KEY ("routineId") REFERENCES public.routines(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.routines
    ADD CONSTRAINT "routines_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.routines
    ADD CONSTRAINT "routines_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.routines
    ADD CONSTRAINT "routines_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT "runs_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT "runs_routineId_fkey" FOREIGN KEY ("routineId") REFERENCES public.routines(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT "runs_sourceMessageId_fkey" FOREIGN KEY ("sourceMessageId") REFERENCES public.messages(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT "runs_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT "runs_taskId_fkey" FOREIGN KEY ("taskId") REFERENCES public.tasks(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT "runs_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_group_members
    ADD CONSTRAINT "scim_group_members_groupId_fkey" FOREIGN KEY ("groupId") REFERENCES public.scim_groups(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_group_members
    ADD CONSTRAINT "scim_group_members_scimUserId_fkey" FOREIGN KEY ("scimUserId") REFERENCES public.scim_users(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_identity_tombstones
    ADD CONSTRAINT "scim_identity_tombstones_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_projection_grants
    ADD CONSTRAINT "scim_projection_grants_scimUserId_fkey" FOREIGN KEY ("scimUserId") REFERENCES public.scim_users(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_projection_grants
    ADD CONSTRAINT "scim_projection_grants_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_subjects
    ADD CONSTRAINT "scim_subjects_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scim_users
    ADD CONSTRAINT "scim_users_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scratchpad_items
    ADD CONSTRAINT "scratchpad_items_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.scratchpad_items
    ADD CONSTRAINT "scratchpad_items_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.secrets
    ADD CONSTRAINT "secrets_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.secrets
    ADD CONSTRAINT "secrets_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.secrets
    ADD CONSTRAINT "secrets_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.session
    ADD CONSTRAINT "session_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.sidebar_pins
    ADD CONSTRAINT "sidebar_pins_collectionId_fkey" FOREIGN KEY ("collectionId") REFERENCES public.collections(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.sidebar_pins
    ADD CONSTRAINT "sidebar_pins_pageId_fkey" FOREIGN KEY ("pageId") REFERENCES public.pages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.sidebar_pins
    ADD CONSTRAINT "sidebar_pins_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.sidebar_pins
    ADD CONSTRAINT "sidebar_pins_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.signup_surveys
    ADD CONSTRAINT "signup_surveys_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_invites
    ADD CONSTRAINT "space_invites_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_invites
    ADD CONSTRAINT "space_invites_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_members
    ADD CONSTRAINT "space_members_organizationId_userId_fkey" FOREIGN KEY ("organizationId", "userId") REFERENCES public.member("organizationId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_members
    ADD CONSTRAINT "space_members_spaceId_organizationId_fkey" FOREIGN KEY ("spaceId", "organizationId") REFERENCES public.spaces(id, "organizationId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_memory_configs
    ADD CONSTRAINT "space_memory_configs_secretId_fkey" FOREIGN KEY ("secretId") REFERENCES public.secrets(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_memory_configs
    ADD CONSTRAINT "space_memory_configs_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_model_preferences
    ADD CONSTRAINT "space_model_preferences_credentialId_userId_fkey" FOREIGN KEY ("credentialId", "userId") REFERENCES public.user_model_credentials(id, "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_model_preferences
    ADD CONSTRAINT "space_model_preferences_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_model_role_choices
    ADD CONSTRAINT "space_model_role_choices_credentialId_userId_fkey" FOREIGN KEY ("credentialId", "userId") REFERENCES public.user_model_credentials(id, "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_model_role_choices
    ADD CONSTRAINT "space_model_role_choices_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_policies
    ADD CONSTRAINT "space_policies_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_setting_overrides
    ADD CONSTRAINT "space_setting_overrides_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_voice_preferences
    ADD CONSTRAINT "space_voice_preferences_credentialId_userId_fkey" FOREIGN KEY ("credentialId", "userId") REFERENCES public.user_voice_credentials(id, "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.space_voice_preferences
    ADD CONSTRAINT "space_voice_preferences_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.spaces
    ADD CONSTRAINT "spaces_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.spaces
    ADD CONSTRAINT "spaces_organizationId_fkey" FOREIGN KEY ("organizationId") REFERENCES public.organization(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.spending_limits
    ADD CONSTRAINT "spending_limits_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.steering_messages
    ADD CONSTRAINT "steering_messages_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.steering_messages
    ADD CONSTRAINT "steering_messages_messageId_fkey" FOREIGN KEY ("messageId") REFERENCES public.messages(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.steering_messages
    ADD CONSTRAINT "steering_messages_runId_fkey" FOREIGN KEY ("runId") REFERENCES public.runs(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.task_callbacks
    ADD CONSTRAINT "task_callbacks_taskId_fkey" FOREIGN KEY ("taskId") REFERENCES public.tasks(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT "tasks_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT "tasks_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.tasks
    ADD CONSTRAINT "tasks_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.taught_skills
    ADD CONSTRAINT "taught_skills_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.taught_skills
    ADD CONSTRAINT "taught_skills_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.thread_reads
    ADD CONSTRAINT "thread_reads_spaceId_userId_fkey" FOREIGN KEY ("spaceId", "userId") REFERENCES public.space_members("spaceId", "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.thread_reads
    ADD CONSTRAINT "thread_reads_threadId_fkey" FOREIGN KEY ("threadId") REFERENCES public.threads(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT "threads_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT "threads_externalConversationId_fkey" FOREIGN KEY ("externalConversationId") REFERENCES public.external_conversations(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT "threads_groupId_fkey" FOREIGN KEY ("groupId") REFERENCES public.chat_groups(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT "threads_helperBotId_fkey" FOREIGN KEY ("helperBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT "threads_memberBotId_fkey" FOREIGN KEY ("memberBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.threads
    ADD CONSTRAINT "threads_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ticket_comments
    ADD CONSTRAINT "ticket_comments_authorBotId_fkey" FOREIGN KEY ("authorBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.ticket_comments
    ADD CONSTRAINT "ticket_comments_authorUserId_fkey" FOREIGN KEY ("authorUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.ticket_comments
    ADD CONSTRAINT "ticket_comments_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.ticket_comments
    ADD CONSTRAINT "ticket_comments_ticketId_fkey" FOREIGN KEY ("ticketId") REFERENCES public.tickets(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.tickets
    ADD CONSTRAINT "tickets_assigneeBotId_fkey" FOREIGN KEY ("assigneeBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.tickets
    ADD CONSTRAINT "tickets_boardId_fkey" FOREIGN KEY ("boardId") REFERENCES public.boards(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.tickets
    ADD CONSTRAINT "tickets_createdByBotId_fkey" FOREIGN KEY ("createdByBotId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.tickets
    ADD CONSTRAINT "tickets_createdByUserId_fkey" FOREIGN KEY ("createdByUserId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE SET NULL;


--
--

ALTER TABLE ONLY public.tickets
    ADD CONSTRAINT "tickets_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.trusted_link_sites
    ADD CONSTRAINT "trusted_link_sites_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_action_approval_rules
    ADD CONSTRAINT "user_action_approval_rules_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_action_auto_review_preferences
    ADD CONSTRAINT "user_action_auto_review_preferences_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_device_connections
    ADD CONSTRAINT "user_device_connections_deviceId_fkey" FOREIGN KEY ("deviceId") REFERENCES public.user_devices(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_devices
    ADD CONSTRAINT "user_devices_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_model_credentials
    ADD CONSTRAINT "user_model_credentials_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_model_preferences
    ADD CONSTRAINT "user_model_preferences_credentialId_userId_fkey" FOREIGN KEY ("credentialId", "userId") REFERENCES public.user_model_credentials(id, "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_model_preferences
    ADD CONSTRAINT "user_model_preferences_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_model_role_choices
    ADD CONSTRAINT "user_model_role_choices_credentialId_userId_fkey" FOREIGN KEY ("credentialId", "userId") REFERENCES public.user_model_credentials(id, "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_model_role_choices
    ADD CONSTRAINT "user_model_role_choices_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_voice_credentials
    ADD CONSTRAINT "user_voice_credentials_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_voice_preferences
    ADD CONSTRAINT "user_voice_preferences_credentialId_userId_fkey" FOREIGN KEY ("credentialId", "userId") REFERENCES public.user_voice_credentials(id, "userId") ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.user_voice_preferences
    ADD CONSTRAINT "user_voice_preferences_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credential_bots
    ADD CONSTRAINT "vault_credential_bots_botId_fkey" FOREIGN KEY ("botId") REFERENCES public.bots(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credential_bots
    ADD CONSTRAINT "vault_credential_bots_credentialId_fkey" FOREIGN KEY ("credentialId") REFERENCES public.vault_credentials(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credential_bots
    ADD CONSTRAINT "vault_credential_bots_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credential_limits
    ADD CONSTRAINT "vault_credential_limits_credentialId_fkey" FOREIGN KEY ("credentialId") REFERENCES public.vault_credentials(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credential_limits
    ADD CONSTRAINT "vault_credential_limits_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credentials
    ADD CONSTRAINT "vault_credentials_spaceId_fkey" FOREIGN KEY ("spaceId") REFERENCES public.spaces(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.vault_credentials
    ADD CONSTRAINT "vault_credentials_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.work_activity_start_tokens
    ADD CONSTRAINT "work_activity_start_tokens_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE ONLY public.work_activity_tokens
    ADD CONSTRAINT "work_activity_tokens_userId_fkey" FOREIGN KEY ("userId") REFERENCES public."user"(id) ON UPDATE CASCADE ON DELETE CASCADE;


--
--

ALTER TABLE public.action_approval_rules ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY action_approval_rules_system ON public.action_approval_rules USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY action_approval_rules_tenant ON public.action_approval_rules USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.agent_imports ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY agent_imports_system ON public.agent_imports USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY agent_imports_tenant ON public.agent_imports USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.agent_secrets ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY agent_secrets_system ON public.agent_secrets USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY agent_secrets_tenant ON public.agent_secrets USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.agent_skill_spaces ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY agent_skill_spaces_system ON public.agent_skill_spaces USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY agent_skill_spaces_tenant ON public.agent_skill_spaces USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.agent_skills ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY agent_skills_available ON public.agent_skills USING ((("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ("allSpaces" OR (EXISTS ( SELECT 1
   FROM public.agent_skill_spaces a
  WHERE ((a."skillId" = agent_skills.id) AND (a."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))))));


--
--

CREATE POLICY agent_skills_organization_manage ON public.agent_skills USING ((("organizationId" IS NOT NULL) AND public.app_manage_organization_item("organizationId")));


--
--

CREATE POLICY agent_skills_organization_read ON public.agent_skills FOR SELECT USING ((("organizationId" IS NOT NULL) AND public.app_organization_item("organizationId")));


--
--

CREATE POLICY agent_skills_system ON public.agent_skills USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY agent_skills_tenant ON public.agent_skills USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.artifacts ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY artifacts_system ON public.artifacts USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY artifacts_tenant ON public.artifacts USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.audit_events ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY audit_events_system ON public.audit_events USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.billing_audit_events ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY billing_audit_events_system ON public.billing_audit_events USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.boards ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY boards_system ON public.boards USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY boards_tenant ON public.boards USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.bot_email_message_labels ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY bot_email_message_labels_system ON public.bot_email_message_labels USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY bot_email_message_labels_tenant ON public.bot_email_message_labels USING ((EXISTS ( SELECT 1
   FROM (public.bot_email_messages m
     JOIN public.email_labels l ON (((l.id = bot_email_message_labels."labelId") AND (l."spaceId" = m."spaceId") AND (l."botId" = m."botId"))))
  WHERE ((m.id = bot_email_message_labels."messageId") AND (m."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.bot_email_messages ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY bot_email_messages_system ON public.bot_email_messages USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY bot_email_messages_tenant ON public.bot_email_messages USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.bot_email_sends ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY bot_email_sends_system ON public.bot_email_sends USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.bot_mcp_servers ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY bot_mcp_servers_system ON public.bot_mcp_servers USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY bot_mcp_servers_tenant ON public.bot_mcp_servers USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.bot_secrets ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY bot_secrets_system ON public.bot_secrets USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY bot_secrets_tenant ON public.bot_secrets USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.bots ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY bots_system ON public.bots USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY bots_tenant ON public.bots USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.call_push_devices ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY call_push_devices_system ON public.call_push_devices USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.capability_install_spaces ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY capability_install_spaces_system ON public.capability_install_spaces USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY capability_install_spaces_tenant ON public.capability_install_spaces USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.capability_installs ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY capability_installs_organization_manage ON public.capability_installs USING ((("organizationId" IS NOT NULL) AND public.app_manage_organization_item("organizationId")));


--
--

CREATE POLICY capability_installs_organization_read ON public.capability_installs FOR SELECT USING ((("organizationId" IS NOT NULL) AND public.app_organization_item("organizationId")));


--
--

CREATE POLICY capability_installs_personal ON public.capability_installs USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

CREATE POLICY capability_installs_system ON public.capability_installs USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.collection_record_activities ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY collection_record_activities_system ON public.collection_record_activities USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY collection_record_activities_tenant ON public.collection_record_activities USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))) AND (EXISTS ( SELECT 1
   FROM (public.collection_records r
     JOIN public.collections c ON (((c.id = r."collectionId") AND (c."spaceId" = r."spaceId"))))
  WHERE ((r.id = collection_record_activities."recordId") AND (r."spaceId" = collection_record_activities."spaceId") AND ((c."memberUserId" IS NULL) OR (c."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))))));


--
--

ALTER TABLE public.collection_record_keys ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY collection_record_keys_system ON public.collection_record_keys USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY collection_record_keys_tenant ON public.collection_record_keys USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (EXISTS ( SELECT 1
   FROM (public.collection_records r
     JOIN public.collections c ON (((c.id = r."collectionId") AND (c."spaceId" = r."spaceId"))))
  WHERE ((r.id = collection_record_keys."recordId") AND (r."collectionId" = collection_record_keys."collectionId") AND (r."spaceId" = collection_record_keys."spaceId") AND ((c."memberUserId" IS NULL) OR (c."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))))));


--
--

ALTER TABLE public.collection_record_relations ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY collection_record_relations_system ON public.collection_record_relations USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY collection_record_relations_tenant ON public.collection_record_relations USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (EXISTS ( SELECT 1
   FROM (public.collection_records r
     JOIN public.collections c ON (((c.id = r."collectionId") AND (c."spaceId" = r."spaceId"))))
  WHERE ((r.id = collection_record_relations."fromRecordId") AND (r."spaceId" = collection_record_relations."spaceId") AND ((c."memberUserId" IS NULL) OR (c."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))))) AND (EXISTS ( SELECT 1
   FROM (public.collection_records r
     JOIN public.collections c ON (((c.id = r."collectionId") AND (c."spaceId" = r."spaceId"))))
  WHERE ((r.id = collection_record_relations."toRecordId") AND (r."spaceId" = collection_record_relations."spaceId") AND ((c."memberUserId" IS NULL) OR (c."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))))));


--
--

ALTER TABLE public.collection_records ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY collection_records_system ON public.collection_records USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY collection_records_tenant ON public.collection_records USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (EXISTS ( SELECT 1
   FROM public.collections c
  WHERE ((c.id = collection_records."collectionId") AND (c."spaceId" = collection_records."spaceId") AND ((c."memberUserId" IS NULL) OR (c."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))))));


--
--

ALTER TABLE public.collections ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY collections_system ON public.collections USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY collections_tenant ON public.collections USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.computer_allowance_grants ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY computer_allowance_grants_system ON public.computer_allowance_grants USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.computer_home_versions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY computer_home_versions_system ON public.computer_home_versions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.computer_runs ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY computer_runs_system ON public.computer_runs USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY computer_runs_tenant ON public.computer_runs USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.computers ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY computers_system ON public.computers USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY computers_tenant ON public.computers USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.connections ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY connections_organization ON public.connections USING ((("organizationId" IS NOT NULL) AND public.app_organization_item("organizationId")));


--
--

CREATE POLICY connections_system ON public.connections USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY connections_tenant ON public.connections USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.device_invocations ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY device_invocations_system ON public.device_invocations USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY device_invocations_tenant ON public.device_invocations USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.email_labels ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY email_labels_system ON public.email_labels USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY email_labels_tenant ON public.email_labels USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (EXISTS ( SELECT 1
   FROM public.bots b
  WHERE ((b.id = email_labels."botId") AND (b."spaceId" = email_labels."spaceId"))))));


--
--

ALTER TABLE public.email_sends ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY email_sends_system ON public.email_sends USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.events ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY events_system ON public.events USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY events_tenant ON public.events USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (EXISTS ( SELECT 1
   FROM public.threads t
  WHERE ((t.id = events."threadId") AND ((t."memberUserId" IS NULL) OR (t."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))))));


--
--

ALTER TABLE public.external_conversations ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY external_conversations_system ON public.external_conversations USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY external_conversations_tenant ON public.external_conversations USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.external_messages ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY external_messages_system ON public.external_messages USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY external_messages_tenant ON public.external_messages USING ((EXISTS ( SELECT 1
   FROM public.external_conversations c
  WHERE ((c.id = external_messages."externalConversationId") AND (c."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.feedback_reports ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY feedback_reports_system ON public.feedback_reports USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY feedback_reports_tenant ON public.feedback_reports USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.home_deletion_notices ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY home_deletion_notices_system ON public.home_deletion_notices USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.mcp_oauth_sessions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY mcp_oauth_sessions_system ON public.mcp_oauth_sessions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY mcp_oauth_sessions_tenant ON public.mcp_oauth_sessions USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.mcp_server_spaces ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY mcp_server_spaces_system ON public.mcp_server_spaces USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY mcp_server_spaces_tenant ON public.mcp_server_spaces USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.mcp_servers ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY mcp_servers_available ON public.mcp_servers USING ((("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ("allSpaces" OR (EXISTS ( SELECT 1
   FROM public.mcp_server_spaces a
  WHERE ((a."serverId" = mcp_servers.id) AND (a."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))))));


--
--

CREATE POLICY mcp_servers_organization ON public.mcp_servers USING ((("organizationId" IS NOT NULL) AND public.app_organization_item("organizationId")));


--
--

CREATE POLICY mcp_servers_system ON public.mcp_servers USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY mcp_servers_tenant ON public.mcp_servers USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.media_charges ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY media_charges_system ON public.media_charges USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.meeting_allowance_uses ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY meeting_allowance_uses_system ON public.meeting_allowance_uses USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.meeting_calendar_authorizations ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY meeting_calendar_authorizations_system ON public.meeting_calendar_authorizations USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY meeting_calendar_authorizations_tenant ON public.meeting_calendar_authorizations USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.meeting_calendar_bookings ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY meeting_calendar_bookings_system ON public.meeting_calendar_bookings USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY meeting_calendar_bookings_tenant ON public.meeting_calendar_bookings USING ((EXISTS ( SELECT 1
   FROM public.meeting_calendar_connections
  WHERE (meeting_calendar_connections.id = meeting_calendar_bookings."connectionId"))));


--
--

ALTER TABLE public.meeting_calendar_connections ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY meeting_calendar_connections_system ON public.meeting_calendar_connections USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY meeting_calendar_connections_tenant ON public.meeting_calendar_connections USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.meeting_calendar_rules ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY meeting_calendar_rules_system ON public.meeting_calendar_rules USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY meeting_calendar_rules_tenant ON public.meeting_calendar_rules USING ((EXISTS ( SELECT 1
   FROM public.meeting_calendar_connections
  WHERE (meeting_calendar_connections.id = meeting_calendar_rules."connectionId"))));


--
--

ALTER TABLE public.meeting_sessions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY meeting_sessions_shared_transcripts ON public.meeting_sessions FOR SELECT USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND "shareTranscript" AND ("closedAt" IS NOT NULL) AND (status = ANY (ARRAY['processing'::text, 'ready'::text]))));


--
--

CREATE POLICY meeting_sessions_system ON public.meeting_sessions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY meeting_sessions_tenant ON public.meeting_sessions USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.member_memory_documents ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY member_memory_documents_system ON public.member_memory_documents USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY member_memory_documents_tenant ON public.member_memory_documents USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.member_memory_revisions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY member_memory_revisions_system ON public.member_memory_revisions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY member_memory_revisions_tenant ON public.member_memory_revisions USING ((EXISTS ( SELECT 1
   FROM public.member_memory_documents d
  WHERE ((d.id = member_memory_revisions."documentId") AND (d."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (d."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.memory_documents ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY memory_documents_system ON public.memory_documents USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY memory_documents_tenant ON public.memory_documents USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.memory_revisions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY memory_revisions_system ON public.memory_revisions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY memory_revisions_tenant ON public.memory_revisions USING ((EXISTS ( SELECT 1
   FROM public.memory_documents d
  WHERE ((d.id = memory_revisions."documentId") AND (d."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.memory_suggestions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY memory_suggestions_system ON public.memory_suggestions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY memory_suggestions_tenant ON public.memory_suggestions USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("proposerUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) OR (EXISTS ( SELECT 1
   FROM public.bots b
  WHERE ((b.id = memory_suggestions."botId") AND (b."userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))) OR (EXISTS ( SELECT 1
   FROM public.space_members m
  WHERE ((m."spaceId" = memory_suggestions."spaceId") AND (m."userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ('owner'::text = ANY (string_to_array(replace(m.role, ' '::text, ''::text), ','::text)))))))));


--
--

ALTER TABLE public.messages ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY messages_system ON public.messages USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY messages_tenant ON public.messages USING ((EXISTS ( SELECT 1
   FROM public.threads t
  WHERE ((t.id = messages."threadId") AND (t."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ((t."memberUserId" IS NULL) OR (t."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))))) WITH CHECK ((EXISTS ( SELECT 1
   FROM public.threads t
  WHERE ((t.id = messages."threadId") AND (t."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ((t."memberUserId" IS NULL) OR (t."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))) AND ((messages.role <> 'user'::text) OR (NOT (EXISTS ( SELECT 1
           FROM public.bots b
          WHERE ((b.id = t."botId") AND (b."conversationMode" = 'private'::text))))))))));


--
--

ALTER TABLE public.messaging_delivery_receipts ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY messaging_delivery_receipts_system ON public.messaging_delivery_receipts USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.messaging_identities ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY messaging_identities_system ON public.messaging_identities USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY messaging_identities_tenant ON public.messaging_identities USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.messaging_install_sessions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY messaging_install_sessions_system ON public.messaging_install_sessions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY messaging_install_sessions_tenant ON public.messaging_install_sessions USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.messaging_installations ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY messaging_installations_system ON public.messaging_installations USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY messaging_installations_tenant ON public.messaging_installations USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.messaging_outbound ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY messaging_outbound_system ON public.messaging_outbound USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY messaging_outbound_tenant ON public.messaging_outbound USING (((EXISTS ( SELECT 1
   FROM public.messaging_identities i
  WHERE ((i.id = messaging_outbound."identityId") AND (i."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))) OR (EXISTS ( SELECT 1
   FROM (public.messages m
     JOIN public.threads t ON ((t.id = m."threadId")))
  WHERE ((m.id = messaging_outbound."sourceMessageId") AND (t."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)))))));


--
--

ALTER TABLE public.model_oauth_sessions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY model_oauth_sessions_system ON public.model_oauth_sessions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY model_oauth_sessions_tenant ON public.model_oauth_sessions USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.native_calendar_requests ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY native_calendar_requests_system ON public.native_calendar_requests USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY native_calendar_requests_tenant ON public.native_calendar_requests USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.organization_login_grants ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY organization_login_grants_system ON public.organization_login_grants USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.organization_logins ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY organization_logins_system ON public.organization_logins USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.organization_model_connections ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY organization_model_connections_system ON public.organization_model_connections USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.page_apps ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_apps_system ON public.page_apps USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.page_comments ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_comments_system ON public.page_comments USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.page_grants ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_grants_system ON public.page_grants USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.page_images ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_images_system ON public.page_images USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY page_images_tenant ON public.page_images USING ((EXISTS ( SELECT 1
   FROM public.pages p
  WHERE ((p.id = page_images."pageId") AND (p."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (p."userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.page_reader_states ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_reader_states_system ON public.page_reader_states USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.page_revision_requests ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_revision_requests_system ON public.page_revision_requests USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.page_versions ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY page_versions_system ON public.page_versions USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY page_versions_tenant ON public.page_versions USING ((EXISTS ( SELECT 1
   FROM public.pages p
  WHERE ((p.id = page_versions."pageId") AND (p."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (p."userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ((p."memberUserId" IS NULL) OR (p."memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))))));


--
--

ALTER TABLE public.pages ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY pages_system ON public.pages USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY pages_tenant ON public.pages USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.payment_wallets ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY payment_wallets_system ON public.payment_wallets USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY payment_wallets_tenant ON public.payment_wallets USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.payments ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY payments_system ON public.payments USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY payments_tenant ON public.payments USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.phone_calls ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY phone_calls_system ON public.phone_calls USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY phone_calls_tenant ON public.phone_calls USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.phone_lines ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY phone_lines_system ON public.phone_lines USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY phone_lines_tenant ON public.phone_lines USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.pruned_message_nonces ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY pruned_message_nonces_system ON public.pruned_message_nonces USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY pruned_message_nonces_tenant ON public.pruned_message_nonces USING ((EXISTS ( SELECT 1
   FROM public.threads t
  WHERE ((t.id = pruned_message_nonces."threadId") AND (t."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.purchases ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY purchases_system ON public.purchases USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY purchases_tenant ON public.purchases USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.push_registrations ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY push_registrations_system ON public.push_registrations USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.routine_items ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY routine_items_system ON public.routine_items USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY routine_items_tenant ON public.routine_items USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.routines ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY routines_system ON public.routines USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY routines_tenant ON public.routines USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.runs ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY runs_system ON public.runs USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY runs_tenant ON public.runs USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.scratchpad_items ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY scratchpad_items_system ON public.scratchpad_items USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY scratchpad_items_tenant ON public.scratchpad_items USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.secrets ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY secrets_organization ON public.secrets USING ((("organizationId" IS NOT NULL) AND public.app_organization_item("organizationId")));


--
--

CREATE POLICY secrets_system ON public.secrets USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY secrets_tenant ON public.secrets USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) OR (("spaceId" IS NULL) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

CREATE POLICY secrets_vault_access_version ON public.secrets AS RESTRICTIVE USING ((((kind !~~ 'run-login:%'::text) AND (kind !~~ 'run-code:%'::text) AND (kind !~~ 'run-code-spent:%'::text) AND (kind !~~ 'run-secret:%'::text)) OR (current_setting('app.vault_access_version'::text, true) = '1'::text) OR public.app_vault_run_unrestricted("userId", "spaceId")));


--
--

ALTER TABLE public.security_events ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY security_events_system ON public.security_events USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.sidebar_pins ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY sidebar_pins_system ON public.sidebar_pins USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY sidebar_pins_tenant ON public.sidebar_pins USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.space_model_role_choices ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY space_model_role_choices_system ON public.space_model_role_choices USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY space_model_role_choices_tenant ON public.space_model_role_choices USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.space_policies ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY space_policies_system ON public.space_policies USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY space_policies_tenant ON public.space_policies USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.space_setting_overrides ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY space_setting_overrides_system ON public.space_setting_overrides USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY space_setting_overrides_tenant ON public.space_setting_overrides USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.speech_costs ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY speech_costs_system ON public.speech_costs USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY speech_costs_tenant ON public.speech_costs FOR SELECT USING ((("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))));


--
--

ALTER TABLE public.spending_limits ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY spending_limits_system ON public.spending_limits USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY spending_limits_tenant ON public.spending_limits USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.steering_messages ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY steering_messages_system ON public.steering_messages USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY steering_messages_tenant ON public.steering_messages USING ((EXISTS ( SELECT 1
   FROM public.bots b
  WHERE ((b.id = steering_messages."botId") AND (b."spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))))));


--
--

ALTER TABLE public.task_callbacks ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY task_callbacks_system ON public.task_callbacks USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY task_callbacks_tenant ON public.task_callbacks USING ((("spaceId" = current_setting('app.space_id'::text, true)) AND ("userId" = current_setting('app.user_id'::text, true))));


--
--

ALTER TABLE public.tasks ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY tasks_system ON public.tasks USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY tasks_tenant ON public.tasks USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.taught_skills ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY taught_skills_system ON public.taught_skills USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY taught_skills_tenant ON public.taught_skills USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.thread_reads ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY thread_reads_system ON public.thread_reads USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY thread_reads_tenant ON public.thread_reads USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND ("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text))));


--
--

ALTER TABLE public.threads ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY threads_system ON public.threads USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY threads_tenant ON public.threads USING ((("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)) AND (("memberUserId" IS NULL) OR ("memberUserId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.ticket_comments ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY ticket_comments_system ON public.ticket_comments USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY ticket_comments_tenant ON public.ticket_comments USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.tickets ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY tickets_system ON public.tickets USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY tickets_tenant ON public.tickets USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.trusted_link_sites ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY trusted_link_sites_system ON public.trusted_link_sites USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY trusted_link_sites_tenant ON public.trusted_link_sites USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.usage_records ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY usage_records_system ON public.usage_records USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY usage_records_tenant ON public.usage_records USING (("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_action_approval_rules ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_action_approval_rules_system ON public.user_action_approval_rules USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_action_approval_rules_tenant ON public.user_action_approval_rules USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_action_auto_review_preferences ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_action_auto_review_preferences_system ON public.user_action_auto_review_preferences USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_action_auto_review_preferences_tenant ON public.user_action_auto_review_preferences USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_model_credentials ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_model_credentials_system ON public.user_model_credentials USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_model_credentials_tenant ON public.user_model_credentials USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_model_preferences ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_model_preferences_system ON public.user_model_preferences USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_model_preferences_tenant ON public.user_model_preferences USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_model_role_choices ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_model_role_choices_system ON public.user_model_role_choices USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_model_role_choices_tenant ON public.user_model_role_choices USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_voice_credentials ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_voice_credentials_system ON public.user_voice_credentials USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_voice_credentials_tenant ON public.user_voice_credentials USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.user_voice_preferences ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY user_voice_preferences_system ON public.user_voice_preferences USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY user_voice_preferences_tenant ON public.user_voice_preferences USING (("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)));


--
--

ALTER TABLE public.vault_credential_bots ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY vault_credential_bots_system ON public.vault_credential_bots USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY vault_credential_bots_tenant ON public.vault_credential_bots USING ((("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))));


--
--

ALTER TABLE public.vault_credential_limits ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY vault_credential_limits_system ON public.vault_credential_limits USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY vault_credential_limits_tenant ON public.vault_credential_limits USING ((("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND ("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text))));


--
--

ALTER TABLE public.vault_credentials ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY vault_credentials_access_version ON public.vault_credentials AS RESTRICTIVE USING (((current_setting('app.vault_access_version'::text, true) = '1'::text) OR ((policy = 'allow'::text) AND public.app_vault_item_unrestricted(id))));


--
--

CREATE POLICY vault_credentials_system ON public.vault_credentials USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

CREATE POLICY vault_credentials_tenant ON public.vault_credentials USING ((("userId" = NULLIF(current_setting('app.user_id'::text, true), ''::text)) AND (("spaceId" IS NULL) OR ("spaceId" = NULLIF(current_setting('app.space_id'::text, true), ''::text)))));


--
--

ALTER TABLE public.work_activity_start_tokens ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY work_activity_start_tokens_system ON public.work_activity_start_tokens USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--

ALTER TABLE public.work_activity_tokens ENABLE ROW LEVEL SECURITY;

--
--

CREATE POLICY work_activity_tokens_system ON public.work_activity_tokens USING (( SELECT public.app_rls_bypass() AS app_rls_bypass));


--
--


