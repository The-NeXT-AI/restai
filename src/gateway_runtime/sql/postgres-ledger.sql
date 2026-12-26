-- Run once as the schema owner, separately from the gateway login.
BEGIN;
CREATE SCHEMA IF NOT EXISTS restai_ledger;
CREATE TABLE IF NOT EXISTS restai_ledger.roots (
    ledger_id text PRIMARY KEY,
    installation uuid NOT NULL DEFAULT gen_random_uuid() UNIQUE,
    version integer NOT NULL DEFAULT 1 CHECK (version = 1),
    head bigint NOT NULL DEFAULT 0 CHECK (head >= 0)
);
CREATE TABLE IF NOT EXISTS restai_ledger.events (
    ledger_id text NOT NULL REFERENCES restai_ledger.roots,
    position bigint NOT NULL CHECK (position > 0),
    payload text NOT NULL CHECK (octet_length(payload) BETWEEN 1 AND 4194304),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (ledger_id, position)
);
CREATE TABLE IF NOT EXISTS restai_ledger.receipts (
    ledger_id text NOT NULL,
    event_id text NOT NULL,
    fingerprint bytea NOT NULL CHECK (octet_length(fingerprint) = 32),
    position bigint NOT NULL,
    PRIMARY KEY (ledger_id, event_id),
    FOREIGN KEY (ledger_id,position) REFERENCES restai_ledger.events DEFERRABLE INITIALLY DEFERRED
);
CREATE TABLE IF NOT EXISTS restai_ledger.accounts (
    ledger_id text NOT NULL REFERENCES restai_ledger.roots,
    account_id numeric(20,0) NOT NULL,
    currency text NOT NULL,
    funded_quanta numeric(20,0) NOT NULL CHECK (funded_quanta BETWEEN 0 AND 18446744073709551615),
    spent_quanta numeric(20,0) NOT NULL CHECK (spent_quanta >= 0),
    held_quanta numeric(20,0) NOT NULL CHECK (held_quanta >= 0),
    available_quanta numeric(20,0) GENERATED ALWAYS AS (funded_quanta-spent_quanta-held_quanta) STORED,
    CHECK (spent_quanta + held_quanta <= funded_quanta),
    PRIMARY KEY (ledger_id, account_id)
);
-- A unique, durable external payment reference credits an account once.
CREATE TABLE IF NOT EXISTS restai_ledger.credits (
    ledger_id text NOT NULL,
    reference text NOT NULL CHECK (length(reference) BETWEEN 1 AND 128),
    account_id numeric(20,0) NOT NULL,
    amount numeric(20,0) NOT NULL CHECK (amount > 0),
    currency text NOT NULL,
    PRIMARY KEY (ledger_id,reference),
    FOREIGN KEY (ledger_id,account_id) REFERENCES restai_ledger.accounts
);
CREATE OR REPLACE FUNCTION restai_ledger.credit(p_ledger text,p_account numeric,p_currency text,p_amount numeric,p_reference text)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
DECLARE n bigint;
BEGIN
    IF p_amount <= 0 OR p_amount <> trunc(p_amount) OR p_account <> trunc(p_account)
       OR p_amount > 18446744073709551615 THEN RAISE EXCEPTION 'invalid credit'; END IF;
    SELECT head INTO STRICT n FROM restai_ledger.roots WHERE ledger_id=p_ledger FOR UPDATE;
    INSERT INTO restai_ledger.credits VALUES (p_ledger,p_reference,p_account,p_amount,p_currency)
        ON CONFLICT DO NOTHING;
    IF NOT FOUND THEN
        IF NOT EXISTS (SELECT 1 FROM restai_ledger.credits WHERE ledger_id=p_ledger AND reference=p_reference
            AND account_id=p_account AND amount=p_amount AND currency=p_currency) THEN
            RAISE EXCEPTION 'credit reference conflict';
        END IF;
        RETURN false;
    END IF;
    UPDATE restai_ledger.accounts SET funded_quanta=funded_quanta+p_amount
        WHERE ledger_id=p_ledger AND account_id=p_account AND currency=p_currency;
    IF NOT FOUND THEN RAISE EXCEPTION 'invalid credit account or currency'; END IF;
    INSERT INTO restai_ledger.events(ledger_id,position,payload)
        VALUES(p_ledger,n+1,json_build_object('event','Credit','account',trunc(p_account),
            'money',trunc(p_amount),'reference',p_reference)::text);
    UPDATE restai_ledger.roots SET head=n+1 WHERE ledger_id=p_ledger;
    RETURN true;
END $$;
REVOKE ALL ON FUNCTION restai_ledger.credit(text,numeric,text,numeric,text) FROM PUBLIC;
COMMIT;
