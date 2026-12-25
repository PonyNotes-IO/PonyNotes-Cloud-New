-- Internal only. No real prices, customers or grants are seeded.
CREATE TABLE af_ai_price_version (
  id bigserial PRIMARY KEY,
  provider text NOT NULL,
  deployment text NOT NULL,
  version text NOT NULL,
  -- P0 enables a single, bounded prompt tier per deployment.
  input_cap int NOT NULL CHECK (input_cap BETWEEN 1 AND 1000000),
  output_cap int NOT NULL CHECK (output_cap BETWEEN 1 AND 32768),
  price_in numeric(14,6) NOT NULL CHECK (price_in > 0),
  price_cache numeric(14,6) NOT NULL CHECK (price_cache BETWEEN 0 AND price_in),
  price_out numeric(14,6) NOT NULL CHECK (price_out > 0),
  cost_in numeric(14,6) NOT NULL CHECK (cost_in >= 0),
  cost_cache numeric(14,6) NOT NULL CHECK (cost_cache >= 0),
  cost_out numeric(14,6) NOT NULL CHECK (cost_out >= 0),
  markup numeric(6,3) NOT NULL DEFAULT 1.5 CHECK (markup >= 1.5),
  enabled boolean NOT NULL DEFAULT false,
  UNIQUE (provider, deployment, version)
);
CREATE UNIQUE INDEX af_ai_one_active_sku ON af_ai_price_version(provider, deployment) WHERE enabled;

CREATE TABLE af_ai_credit_bucket (
  id bigserial PRIMARY KEY,
  uid bigint NOT NULL,
  source text NOT NULL CHECK (source IN ('PILOT','TEST')),
  source_id text NOT NULL,
  total numeric(14,4) NOT NULL CHECK (total > 0),
  remaining numeric(14,4) NOT NULL,
  frozen numeric(14,4) NOT NULL DEFAULT 0,
  starts_at timestamptz NOT NULL DEFAULT now(),
  expires_at timestamptz NOT NULL,
  CHECK (expires_at > starts_at AND frozen >= 0 AND remaining >= frozen AND total >= remaining),
  UNIQUE (uid, source, source_id)
);
CREATE INDEX af_ai_bucket_priority ON af_ai_credit_bucket(uid,expires_at,id);

CREATE TABLE af_ai_billing_turn (
  id uuid PRIMARY KEY,
  actor_uid bigint NOT NULL,
  payer_uid bigint NOT NULL,
  workspace_id uuid,
  request_id uuid NOT NULL,
  fingerprint text NOT NULL,
  scene text NOT NULL,
  price jsonb NOT NULL,
  status text NOT NULL CHECK (status IN ('RESERVED','PENDING_USAGE','SETTLED','RELEASED')),
  reserved numeric(14,4) NOT NULL CHECK (reserved > 0),
  charged numeric(14,4) NOT NULL DEFAULT 0 CHECK (charged BETWEEN 0 AND reserved),
  reason text,
  stop_requested boolean NOT NULL DEFAULT false,
  created_at timestamptz NOT NULL DEFAULT now(),
  deadline timestamptz NOT NULL DEFAULT now() + interval '15 minutes',
  UNIQUE (actor_uid,request_id)
);
CREATE INDEX af_ai_turn_due ON af_ai_billing_turn(deadline) WHERE status IN ('RESERVED','PENDING_USAGE');
CREATE INDEX af_ai_turn_history ON af_ai_billing_turn(actor_uid,created_at DESC);

-- Includes shadow samples. No prompt, response, key, or raw provider body.
CREATE TABLE af_ai_model_call (
  id bigserial PRIMARY KEY,
  turn_id uuid UNIQUE REFERENCES af_ai_billing_turn(id),
  payer_uid bigint NOT NULL,
  scene text NOT NULL,
  provider text NOT NULL,
  deployment text NOT NULL,
  upstream_id text,
  usage_detail jsonb,
  price_version text,
  list_cost numeric(24,12),
  estimated_cost numeric(24,12),
  quoted numeric(18,4),
  outcome text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX af_ai_sample_time ON af_ai_model_call(created_at);

CREATE TABLE af_ai_credit_ledger (
  id bigserial PRIMARY KEY,
  bucket_id bigint NOT NULL REFERENCES af_ai_credit_bucket(id),
  turn_id uuid REFERENCES af_ai_billing_turn(id),
  kind text NOT NULL CHECK (kind IN ('GRANT','HOLD','DEBIT','RELEASE','EXPIRE')),
  amount numeric(14,4) NOT NULL CHECK (amount > 0),
  created_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (bucket_id,turn_id,kind)
);
CREATE UNIQUE INDEX af_ai_grant_once ON af_ai_credit_ledger(bucket_id,kind) WHERE kind='GRANT';
CREATE INDEX af_ai_ledger_turn ON af_ai_credit_ledger(turn_id);

-- Allowlist and test grant are managed by operators. No public mint endpoint.
CREATE TABLE af_ai_pilot (
  uid bigint PRIMARY KEY,
  enabled boolean NOT NULL DEFAULT true,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE FUNCTION af_ai_grant_pilot() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  WITH new_bucket AS (
    INSERT INTO af_ai_credit_bucket(uid,source,source_id,total,remaining,expires_at)
    VALUES (NEW.uid,'PILOT','p0',30,30,now()+interval '365 days')
    ON CONFLICT DO NOTHING RETURNING id
  )
  INSERT INTO af_ai_credit_ledger(bucket_id,kind,amount) SELECT id,'GRANT',30 FROM new_bucket;
  RETURN NEW;
END $$;
CREATE TRIGGER af_ai_pilot_grant AFTER INSERT ON af_ai_pilot
  FOR EACH ROW EXECUTE FUNCTION af_ai_grant_pilot();
