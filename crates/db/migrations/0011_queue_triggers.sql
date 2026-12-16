-- 0011_queue_triggers: point the two queue-writing trigger functions
-- at the queue their owner (S4) names (OPS-2 S3). The triggers
-- themselves stay as the base schema created them; only the function
-- bodies are replaced. Each body first reads rakazo_queue_owner:
-- 'rust' enqueues into rakazo_jobs with ENQUEUE_JOB_SQL conflict
-- semantics (an existing keyed row is reset unless a live claim holds
-- it), 'typescript' keeps the original graphile-worker body verbatim.
-- The functions run as the login that changed the row (never SECURITY
-- DEFINER): that login needs INSERT on rakazo_jobs, USAGE on its
-- sequence and SELECT on rakazo_queue_owner, all granted to
-- rakazo_app by the runtime-role provision (R4).
-- OPS-21 flips rakazo_queue_owner when the way back closes.

CREATE OR REPLACE FUNCTION schedule_run_reply_delivery() RETURNS trigger
LANGUAGE plpgsql AS $reply$
BEGIN
  IF EXISTS (SELECT 1 FROM public.rakazo_queue_owner WHERE owner = 'rust') THEN
    INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key)
    VALUES (
      'messaging.reply',
      jsonb_build_object('runId', NEW.id),
      NULL,
      CASE WHEN NEW.status = 'cancelled' THEN now() ELSE now() + interval '90 seconds' END,
      25,
      'messaging.reply:' || NEW.id
    )
    ON CONFLICT (key) DO UPDATE SET
      task = EXCLUDED.task, payload = EXCLUDED.payload,
      queue_name = EXCLUDED.queue_name, run_at = EXCLUDED.run_at,
      max_attempts = EXCLUDED.max_attempts,
      attempts = 0, locked_at = NULL, locked_by = NULL, updated_at = now()
    WHERE public.rakazo_jobs.key IS NOT NULL AND public.rakazo_jobs.locked_by IS NULL;
  ELSIF to_regnamespace('graphile_worker') IS NOT NULL THEN
    PERFORM graphile_worker.add_job(
      'messaging.reply',
      json_build_object('runId', NEW.id),
      run_at => CASE WHEN NEW.status = 'cancelled' THEN now() ELSE now() + interval '90 seconds' END,
      job_key => 'messaging.reply:' || NEW.id
    );
  END IF;
  RETURN NEW;
END;
$reply$;

CREATE OR REPLACE FUNCTION schedule_departed_calendar_disconnect() RETURNS trigger
LANGUAGE plpgsql AS $departure$
DECLARE
  connection_id TEXT;
BEGIN
  UPDATE meeting_calendar_connections
    SET disconnecting = true
    WHERE "spaceId" = OLD."spaceId" AND "userId" = OLD."userId" AND NOT disconnecting
    RETURNING id INTO connection_id;

  IF connection_id IS NOT NULL THEN
    IF EXISTS (SELECT 1 FROM public.rakazo_queue_owner WHERE owner = 'rust') THEN
      INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key)
      VALUES (
        'meeting.calendar-sync',
        jsonb_build_object('connectionId', connection_id),
        'meeting-calendar:' || connection_id,
        now() + interval '65 seconds',
        25,
        'meeting-calendar:disconnect:' || connection_id
      )
      ON CONFLICT (key) DO UPDATE SET
        task = EXCLUDED.task, payload = EXCLUDED.payload,
        queue_name = EXCLUDED.queue_name, run_at = EXCLUDED.run_at,
        max_attempts = EXCLUDED.max_attempts,
        attempts = 0, locked_at = NULL, locked_by = NULL, updated_at = now()
      WHERE public.rakazo_jobs.key IS NOT NULL AND public.rakazo_jobs.locked_by IS NULL;
    ELSIF to_regnamespace('graphile_worker') IS NOT NULL THEN
      PERFORM graphile_worker.add_job(
        'meeting.calendar-sync',
        json_build_object('connectionId', connection_id),
        queue_name => 'meeting-calendar:' || connection_id,
        run_at => now() + interval '65 seconds',
        job_key => 'meeting-calendar:disconnect:' || connection_id
      );
    END IF;
  END IF;
  RETURN OLD;
END;
$departure$;
