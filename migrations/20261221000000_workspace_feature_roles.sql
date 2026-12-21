-- Store grants on the membership so leaving and rejoining cannot restore old grants.
ALTER TABLE af_workspace_member
  ADD COLUMN knowledge_role text CHECK (knowledge_role IN ('none','member','admin')),
  ADD COLUMN agent_role text CHECK (agent_role IN ('none','member','admin'));

-- Assign defaults once. Subsequent note role changes must not change either grant.
CREATE FUNCTION af_init_feature_roles() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  initial_role text := CASE NEW.role_id WHEN 1 THEN 'admin' WHEN 2 THEN 'member' ELSE 'none' END;
BEGIN
  NEW.knowledge_role := COALESCE(NEW.knowledge_role, initial_role);
  NEW.agent_role := COALESCE(NEW.agent_role, initial_role);
  RETURN NEW;
END;
$$;
CREATE TRIGGER af_init_feature_roles BEFORE INSERT ON af_workspace_member
  FOR EACH ROW EXECUTE FUNCTION af_init_feature_roles();

UPDATE af_workspace_member
SET knowledge_role = CASE role_id WHEN 1 THEN 'admin' WHEN 2 THEN 'member' ELSE 'none' END,
    agent_role = CASE role_id WHEN 1 THEN 'admin' WHEN 2 THEN 'member' ELSE 'none' END;
ALTER TABLE af_workspace_member
  ALTER COLUMN knowledge_role SET NOT NULL,
  ALTER COLUMN agent_role SET NOT NULL;

CREATE VIEW af_workspace_feature_roles AS
SELECT m.uid, m.workspace_id, w.workspace_name, w.owner_uid,
       CASE WHEN w.owner_uid=m.uid THEN 'admin' ELSE m.knowledge_role END AS knowledge_role,
       CASE WHEN w.owner_uid=m.uid THEN 'admin' ELSE m.agent_role END AS agent_role
FROM af_workspace_member m JOIN af_workspace w USING (workspace_id)
WHERE w.deleted_at IS NULL;
