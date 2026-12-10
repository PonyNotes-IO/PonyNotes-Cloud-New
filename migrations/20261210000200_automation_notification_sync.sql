CREATE TABLE af_automation_notification_sync (
  uid BIGINT PRIMARY KEY REFERENCES af_user(uid) ON DELETE CASCADE,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  history_through TIMESTAMPTZ NOT NULL DEFAULT now(),
  due_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX af_automation_notification_sync_due ON af_automation_notification_sync (due_at);
ALTER TABLE af_automation_notification_sync ENABLE ROW LEVEL SECURITY;

-- Existing automation history is not a new set of unread notifications.
INSERT INTO af_automation_notification_sync (uid)
SELECT DISTINCT uid FROM af_agent_automations;
