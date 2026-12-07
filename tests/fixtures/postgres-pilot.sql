\set ON_ERROR_STOP on

\getenv read_password PILOT_READ_PASSWORD
\getenv a_password PILOT_A_PASSWORD
\getenv b_password PILOT_B_PASSWORD
CREATE ROLE pilot_a_read LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD :'read_password';
CREATE ROLE pilot_a LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD :'a_password';
CREATE ROLE pilot_b LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD :'b_password';
REVOKE ALL ON DATABASE pilot FROM PUBLIC;
GRANT CONNECT ON DATABASE pilot TO pilot_a_read, pilot_a, pilot_b;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;

CREATE SCHEMA app;
CREATE SCHEMA private;
CREATE TABLE private.credentials (id integer PRIMARY KEY, value text);
INSERT INTO private.credentials VALUES (1, 'pilot-private-sentinel');

CREATE TABLE app.accounts (id integer PRIMARY KEY, name text NOT NULL);
CREATE TABLE app.notes (
    id uuid PRIMARY KEY,
    account_id integer NOT NULL REFERENCES app.accounts(id),
    tenant text NOT NULL CHECK (tenant IN ('a', 'b')),
    body text NOT NULL
);
CREATE TABLE private.audit (
    note_id uuid PRIMARY KEY REFERENCES app.notes(id) ON DELETE CASCADE
);

INSERT INTO app.accounts VALUES (1, 'Shared account');
INSERT INTO app.notes VALUES
    ('00000000-0000-4000-8000-000000000001', 1, 'a', 'alpha-only'),
    ('00000000-0000-4000-8000-000000000002', 1, 'b', 'bravo-only');

ALTER TABLE app.notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_notes ON app.notes
    USING (tenant = CASE current_user WHEN 'pilot_b' THEN 'b' WHEN 'pilot_a' THEN 'a' WHEN 'pilot_a_read' THEN 'a' END)
    WITH CHECK (tenant = CASE current_user WHEN 'pilot_b' THEN 'b' WHEN 'pilot_a' THEN 'a' WHEN 'pilot_a_read' THEN 'a' END);

CREATE FUNCTION app.visible_note_count() RETURNS bigint
    LANGUAGE sql STABLE SECURITY INVOKER AS 'SELECT count(*) FROM app.notes';
REVOKE EXECUTE ON FUNCTION app.visible_note_count() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION app.visible_note_count() TO pilot_a, pilot_b;

CREATE FUNCTION private.record_note() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    INSERT INTO private.audit VALUES (NEW.id);
    IF NEW.body = 'pilot-interrupt' THEN
        PERFORM pg_sleep(8);
    END IF;
    RETURN NEW;
END;
$$;
REVOKE EXECUTE ON FUNCTION private.record_note() FROM PUBLIC;
CREATE TRIGGER record_note AFTER INSERT ON app.notes
    FOR EACH ROW EXECUTE FUNCTION private.record_note();

GRANT USAGE ON SCHEMA app TO pilot_a_read, pilot_a, pilot_b;
GRANT SELECT ON app.accounts, app.notes TO pilot_a_read, pilot_a, pilot_b;
GRANT INSERT, UPDATE, DELETE ON app.notes TO pilot_a, pilot_b;
