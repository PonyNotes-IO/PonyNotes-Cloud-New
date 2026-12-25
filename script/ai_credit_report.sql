-- Read-only. Only aggregate figures leave this report. Dates use the DB session timezone.
WITH calls AS (
  SELECT c.*, t.charged, t.status,
         CASE WHEN c.turn_id IS NULL THEN 'shadow' ELSE 'pilot' END AS mode,
         CASE WHEN c.quoted IS NOT NULL THEN
           ceil((( (c.usage_detail->>'input')::numeric - (c.usage_detail->>'cached')::numeric )
                * p.price_in + (c.usage_detail->>'cached')::numeric * p.price_cache
                + (c.usage_detail->>'output')::numeric * p.price_out)
                * p.markup * 2000 / 1000000) / 100
         END AS replay
    FROM af_ai_model_call c
    LEFT JOIN af_ai_billing_turn t ON t.id=c.turn_id
    LEFT JOIN af_ai_price_version p ON (p.provider,p.deployment,p.version)
                                    = (c.provider,c.deployment,c.price_version)
   WHERE c.created_at >= now() - interval '7 days'
)
SELECT created_at::date AS day, mode, scene, provider, deployment, price_version,
       count(*) AS samples,
       count(*) FILTER (WHERE outcome IN ('success','missing_usage')) AS completed,
       count(*) FILTER (WHERE outcome='missing_usage') AS missing_usage,
       round(100.0 * count(quoted) FILTER (WHERE outcome='success') /
         nullif(count(*) FILTER (WHERE outcome IN ('success','missing_usage')),0), 2) AS priced_pct,
       count(*) FILTER (WHERE quoted IS DISTINCT FROM replay) AS mismatch,
       count(*) FILTER (WHERE outcome IN ('disconnected','interrupted')) AS interrupted,
       count(*) FILTER (WHERE outcome='cap_exceeded') AS over_cap,
       sum(list_cost) AS list_yuan, sum(estimated_cost) AS purchase_estimate_yuan,
       sum(quoted) AS calculated_credits, sum(charged) AS charged_credits
  FROM calls
 GROUP BY 1,2,3,4,5,6 ORDER BY 1 DESC,2,3,4,5,6;

SELECT scene, outcome, count(*) AS samples, count(usage_detail) AS with_usage
  FROM af_ai_model_call WHERE created_at >= now() - interval '7 days'
 GROUP BY scene,outcome ORDER BY scene,outcome;

SELECT count(*) AS overdue_holds FROM af_ai_billing_turn
 WHERE status IN ('RESERVED','PENDING_USAGE') AND deadline <= now();

-- Empty result expected. Compare bucket balances and settled debits to the journal.
WITH journal AS (
  SELECT bucket_id,
         sum(CASE kind WHEN 'GRANT' THEN amount WHEN 'DEBIT' THEN -amount
                       WHEN 'EXPIRE' THEN -amount ELSE 0 END) AS balance,
         sum(CASE kind WHEN 'HOLD' THEN amount WHEN 'DEBIT' THEN -amount
                       WHEN 'RELEASE' THEN -amount ELSE 0 END) AS held
    FROM af_ai_credit_ledger GROUP BY bucket_id
)
SELECT b.id AS inconsistent_bucket FROM af_ai_credit_bucket b
  LEFT JOIN journal j ON j.bucket_id=b.id
 WHERE b.remaining IS DISTINCT FROM j.balance OR b.frozen IS DISTINCT FROM j.held;

SELECT t.id AS inconsistent_turn FROM af_ai_billing_turn t
  LEFT JOIN af_ai_credit_ledger l ON l.turn_id=t.id AND l.kind='DEBIT'
 GROUP BY t.id HAVING t.charged <> coalesce(sum(l.amount),0);
