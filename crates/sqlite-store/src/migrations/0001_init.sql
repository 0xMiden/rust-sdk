-- The data of the client, as protobuf messages. The client reaches it only through the typed store
-- methods.
CREATE TABLE client_config (
    name  TEXT NOT NULL,
    value BLOB NOT NULL,

    PRIMARY KEY (name),
    CONSTRAINT client_config_name_is_not_empty CHECK (length(name) > 0)
) WITHOUT ROWID, STRICT;

-- The values of the user of the client.
CREATE TABLE user_settings (
    name  TEXT NOT NULL,
    value BLOB NOT NULL,

    PRIMARY KEY (name),
    CONSTRAINT user_setting_name_is_not_empty CHECK (length(name) > 0)
) WITHOUT ROWID, STRICT;

-- Create account_code table
CREATE TABLE account_code (
    commitment BLOB NOT NULL,   -- commitment to the account code
    code BLOB NOT NULL,         -- serialized account code.
    PRIMARY KEY (commitment)
) STRICT;

-- ── Account headers ──────────────────────────────────────────────────────

-- Latest account header: one row per account (current state).
CREATE TABLE latest_account_headers (
    id BLOB NOT NULL,                        -- serialized account ID
    account_commitment BLOB NOT NULL UNIQUE, -- account state commitment
    code_commitment BLOB NOT NULL,           -- commitment to the account code
    storage_commitment BLOB NOT NULL,        -- commitment to the account storage
    vault_root BLOB NOT NULL,                -- root of the account vault Merkle tree
    nonce INTEGER NOT NULL,                  -- account nonce
    account_seed BLOB NULL,                  -- seed used to generate the ID; NULL for non-new accounts
    locked INTEGER NOT NULL,                 -- whether the account is locked
    watched INTEGER NOT NULL DEFAULT FALSE,  -- Whether the account is tracked in watch mode
    PRIMARY KEY (id),
    FOREIGN KEY (code_commitment) REFERENCES account_code(commitment)
) STRICT;

-- Historical account headers: stores old headers that were replaced by newer states.
-- Each row represents a previous account state that was superseded at replaced_at_nonce.
CREATE TABLE historical_account_headers (
    id BLOB NOT NULL,                        -- serialized account ID
    account_commitment BLOB NOT NULL,        -- commitment of this old state
    code_commitment BLOB NOT NULL,           -- commitment to the old account code
    storage_commitment BLOB NOT NULL,        -- commitment to the old account storage
    vault_root BLOB NOT NULL,                -- root of the old account vault Merkle tree
    nonce INTEGER NOT NULL,                  -- nonce of this old state
    account_seed BLOB NULL,                  -- seed used to generate the ID; NULL for non-new accounts
    locked INTEGER NOT NULL,                 -- whether the account was locked
    replaced_at_nonce INTEGER NOT NULL,      -- nonce of the new state that replaced this one
    PRIMARY KEY (account_commitment),
    FOREIGN KEY (code_commitment) REFERENCES account_code(commitment),

    CONSTRAINT check_seed_nonzero CHECK (NOT (nonce = 0 AND account_seed IS NULL))
) STRICT;
CREATE INDEX idx_historical_account_headers_id_replaced_at ON historical_account_headers(id, replaced_at_nonce DESC);

-- ── Account storage (latest + historical) ────────────────────────────────

CREATE TABLE latest_account_storage (
    account_id BLOB NOT NULL,     -- serialized account ID
    slot_name TEXT NOT NULL,      -- name of the storage slot
    slot_value BLOB NULL,         -- top-level value of the slot (for maps, contains the root)
    slot_type INTEGER NOT NULL,   -- type of the slot (0 = Value, 1 = Map)
    PRIMARY KEY (account_id, slot_name)
) WITHOUT ROWID, STRICT;

-- Historical account storage: stores old slot values that were replaced.
-- NULL old_slot_value means the slot didn't exist before (was created at replaced_at_nonce).
CREATE TABLE historical_account_storage (
    account_id BLOB NOT NULL,           -- serialized account ID
    replaced_at_nonce INTEGER NOT NULL, -- nonce at which this old value was replaced
    slot_name TEXT NOT NULL,            -- name of the storage slot
    old_slot_value BLOB NULL,           -- old top-level value (NULL = slot was new)
    slot_type INTEGER NOT NULL,         -- type of the slot (0 = Value, 1 = Map)
    PRIMARY KEY (account_id, replaced_at_nonce, slot_name)
) WITHOUT ROWID, STRICT;

-- ── Storage map entries (latest + historical) ────────────────────────────

CREATE TABLE latest_storage_map_entries (
    account_id BLOB NOT NULL,   -- account ID
    slot_name TEXT NOT NULL,    -- name of the storage slot this entry belongs to
    key BLOB NOT NULL,          -- map entry key
    value BLOB NOT NULL,        -- map entry value
    PRIMARY KEY (account_id, slot_name, key)
) WITHOUT ROWID, STRICT;

-- Historical storage map entries: stores old map entry values that were replaced.
-- NULL old_value means the entry didn't exist before (was created at replaced_at_nonce).
CREATE TABLE historical_storage_map_entries (
    account_id BLOB NOT NULL,           -- account ID
    replaced_at_nonce INTEGER NOT NULL, -- nonce at which this old entry was replaced
    slot_name TEXT NOT NULL,            -- name of the storage slot this entry belongs to
    key BLOB NOT NULL,                  -- map entry key
    old_value BLOB NULL,                -- old map entry value (NULL = entry was new)
    PRIMARY KEY (account_id, replaced_at_nonce, slot_name, key)
) WITHOUT ROWID, STRICT;

-- ── Account assets (latest + historical) ─────────────────────────────────

CREATE TABLE latest_account_assets (
    account_id BLOB NOT NULL,        -- account ID
    asset_id BLOB NOT NULL,          -- asset's asset id
    asset BLOB NOT NULL,             -- serialized asset value
    PRIMARY KEY (account_id, asset_id)
) WITHOUT ROWID, STRICT;

-- Historical account assets: stores old assets that were replaced.
-- NULL old_asset means the asset didn't exist before (was created at replaced_at_nonce).
CREATE TABLE historical_account_assets (
    account_id BLOB NOT NULL,           -- account ID
    replaced_at_nonce INTEGER NOT NULL, -- nonce at which this old asset was replaced
    asset_id BLOB NOT NULL,             -- asset key in the vault's underlying SMT
    old_asset BLOB NULL,                -- old serialized asset value (NULL = asset was new)
    PRIMARY KEY (account_id, replaced_at_nonce, asset_id)
) WITHOUT ROWID, STRICT;

-- ── Foreign account code ─────────────────────────────────────────────────

CREATE TABLE foreign_account_code(
    account_id BLOB NOT NULL,
    code_commitment BLOB NOT NULL,
    PRIMARY KEY (account_id),
    FOREIGN KEY (code_commitment) REFERENCES account_code(commitment)
) STRICT;

-- SQLite does not index foreign key child columns automatically. These indices prevent account
-- code garbage collection from scanning a complete table for each candidate commitment.
CREATE INDEX idx_latest_account_headers_code_commitment ON latest_account_headers(code_commitment);
CREATE INDEX idx_historical_account_headers_code_commitment ON historical_account_headers(code_commitment);
CREATE INDEX idx_foreign_account_code_code_commitment ON foreign_account_code(code_commitment);

-- ── Account witnesses ────────────────────────────────────────────────────

-- A row registers the account. The witness stays NULL until the first refresh fills it in.
--
-- The sync writes the witness together with the sync height. Thus, a stored witness always opens
-- under the account root of the block at the sync height.
CREATE TABLE account_witnesses (
    account_id BLOB NOT NULL,  -- serialized account ID
    witness    BLOB NULL,      -- serialized AccountWitness; NULL until the first refresh

    PRIMARY KEY (account_id)
) WITHOUT ROWID;

-- ── Transactions ─────────────────────────────────────────────────────────

CREATE TABLE transactions (
    id BLOB NOT NULL,                                -- Transaction ID (commitment of various components)
    details BLOB NOT NULL,                           -- Serialized transaction details
    script_root BLOB,                                -- Transaction script root
    status_variant INTEGER NOT NULL,                 -- Status variant identifier
    status BLOB NOT NULL,                            -- Serialized transaction status
    FOREIGN KEY (script_root) REFERENCES transaction_scripts(script_root),
    PRIMARY KEY (id)
) WITHOUT ROWID, STRICT;
-- Pending (0), stale (3) and draft (4) transactions.
CREATE INDEX idx_transactions_open ON transactions(status_variant) WHERE status_variant IN (0, 3, 4);

-- Account change of each pending or stale transaction, to apply again if a stale one commits.
CREATE TABLE transaction_account_updates (
    transaction_id BLOB NOT NULL,                    -- ID of the transaction that makes the change
    account_id BLOB NOT NULL,                        -- ID of the account that the transaction changes
    nonce INTEGER NOT NULL,                          -- Account nonce after the transaction
    vault_root BLOB NOT NULL,                        -- Vault root after the transaction
    storage_commitment BLOB NOT NULL,                -- Storage commitment after the transaction
    code_commitment BLOB NOT NULL,                   -- Code commitment after the transaction
    account_patch BLOB NOT NULL,                     -- Serialized account patch of the transaction
    FOREIGN KEY (transaction_id) REFERENCES transactions(id),
    PRIMARY KEY (transaction_id)
) WITHOUT ROWID, STRICT;


CREATE TABLE transaction_logs (
    transaction_id BLOB NOT NULL,                    -- ID of the transaction that emitted the log
    log_index INTEGER NOT NULL,                      -- Position of the log in emission order
    emitter BLOB NOT NULL,                           -- ID of the account that emitted the log
    topic BLOB NOT NULL,                             -- Log topic (suffix, then prefix)
    content BLOB NOT NULL,                           -- Content words of the log, concatenated
    FOREIGN KEY (transaction_id) REFERENCES transactions(id),
    PRIMARY KEY (transaction_id, log_index)
) WITHOUT ROWID, STRICT;
CREATE INDEX idx_transaction_logs_topic ON transaction_logs(topic);


CREATE TABLE transaction_scripts (
    script_root BLOB NOT NULL,                       -- Transaction script root
    script BLOB,                                     -- serialized Transaction script

    PRIMARY KEY (script_root)
) WITHOUT ROWID, STRICT;

-- ── Notes ────────────────────────────────────────────────────────────────

CREATE TABLE input_notes (
    details_commitment BLOB NOT NULL,                       -- commitment to the note details (recipient + assets); stable across the note's lifecycle and independent of metadata
    note_id BLOB NULL,                                      -- the full note id (hash(details_commitment, metadata_commitment)); NULL until metadata is known
    assets BLOB NOT NULL,                                   -- the serialized list of assets
    attachments BLOB NOT NULL,                              -- the serialized NoteAttachments
    serial_number BLOB NOT NULL,                            -- the serial number of the note
    inputs BLOB NOT NULL,                                   -- the serialized list of note inputs
    script_root BLOB NOT NULL,                              -- the script root of the note, used to join with the notes_scripts table
    nullifier BLOB NULL,                                    -- the nullifier of the note, used to query by nullifier; NULL until metadata is known
    state_discriminant INTEGER NOT NULL,                    -- state discriminant of the note, used to query by state
    state BLOB NOT NULL,                                    -- serialized note state
    created_at INTEGER NOT NULL,                            -- timestamp of the note creation/import
    consumed_block_height INTEGER NULL,                     -- block height at which the note was consumed; NULL for non-consumed notes
    consumed_tx_order INTEGER NULL,                         -- position of the consuming transaction in its block; NULL if the position is not known or the note is not consumed
    consumer_account_id BLOB NULL,                          -- serialized account ID that consumed this note; NULL for non-consumed or externally consumed notes

    PRIMARY KEY (details_commitment),
    FOREIGN KEY (script_root) REFERENCES notes_scripts(script_root)
) WITHOUT ROWID, STRICT;
CREATE INDEX idx_input_notes_state ON input_notes(state_discriminant, nullifier);
CREATE INDEX idx_input_notes_nullifier ON input_notes(nullifier);
CREATE INDEX idx_input_notes_note_id ON input_notes(note_id);
CREATE INDEX idx_input_notes_consumption ON input_notes(consumer_account_id, consumed_block_height, consumed_tx_order);
CREATE INDEX idx_input_notes_script_root ON input_notes(script_root);

CREATE TABLE output_notes (
    details_commitment BLOB NOT NULL,                       -- commitment to the note details (recipient + assets); primary key
    note_id BLOB NOT NULL,                                  -- the full note id (hash(details_commitment, metadata_commitment))
    recipient_digest BLOB NOT NULL,                         -- the note recipient
    assets BLOB NOT NULL,                                   -- the serialized NoteAssets, including vault commitment and list of assets
    metadata BLOB NOT NULL,                                 -- serialized metadata
    nullifier BLOB NULL,
    expected_height INTEGER NOT NULL,                       -- the block height after which the note is expected to be created
    script_root BLOB NULL,                                  -- the root of the note's script (NULL if the full note details are unknown)
    state_discriminant INTEGER NOT NULL,                    -- state discriminant of the note, used to query by state
    state BLOB NOT NULL,                                    -- serialized note state
    attachments BLOB NOT NULL,

    PRIMARY KEY (details_commitment),
    FOREIGN KEY (script_root) REFERENCES notes_scripts(script_root)
) WITHOUT ROWID, STRICT;
CREATE INDEX idx_output_notes_state ON output_notes(state_discriminant);
CREATE INDEX idx_output_notes_nullifier ON output_notes(nullifier);
CREATE INDEX idx_output_notes_note_id ON output_notes(note_id);

CREATE TABLE notes_scripts (
    script_root BLOB NOT NULL,                       -- Note script root
    serialized_note_script BLOB NOT NULL,            -- NoteScript, serialized

    PRIMARY KEY (script_root)
) STRICT;

-- ── Chain anchors & tags ─────────────────────────────────────────────────

-- One row for each block number that a state sync reached. The row with the highest block number
-- is the current sync height.
-- The INTEGER primary key is the rowid alias, so a MAX or ORDER BY DESC query is a direct seek.
CREATE TABLE chain_anchors (
    block_num INTEGER NOT NULL, -- the block number of a state sync
    peaks BLOB NOT NULL,        -- serialized MMR peaks committed by the header of the block
    PRIMARY KEY (block_num)
) STRICT;

-- WITHOUT ROWID stores the table as a single B-tree keyed by (tag, source), so no separate
-- unique index is needed. The primary key also enforces tag idempotency: `add_note_tag` uses
-- `INSERT OR IGNORE` so a repeated (tag, source) pair is a no-op instead of a duplicated row.
CREATE TABLE tags (
    tag BLOB NOT NULL,     -- the serialized tag
    source BLOB NOT NULL,  -- the serialized tag source
    PRIMARY KEY (tag, source)
) STRICT, WITHOUT ROWID;

-- insert initial row into chain_anchors table
INSERT OR IGNORE INTO chain_anchors (block_num, peaks)
SELECT 0, X''
WHERE (
    SELECT COUNT(*) FROM chain_anchors
) = 0;

-- ── Block headers & partial blockchain ───────────────────────────────────

CREATE TABLE block_headers (
    block_num INTEGER NOT NULL,           -- block number
    header BLOB NOT NULL,                 -- serialized block header
    has_client_notes INTEGER NOT NULL,    -- whether the block has notes relevant to the client
    PRIMARY KEY (block_num)
) STRICT;
CREATE INDEX IF NOT EXISTS idx_block_headers_has_notes ON block_headers(block_num) WHERE has_client_notes = 1;

CREATE TABLE partial_blockchain_nodes (
    id INTEGER NOT NULL,            -- in-order index of the internal MMR node
    node BLOB NOT NULL,             -- internal node value (commitment)
    PRIMARY KEY (id)
) WITHOUT ROWID, STRICT;

-- ── Addresses ────────────────────────────────────────────────────────────

CREATE TABLE addresses (
    address BLOB NOT NULL,          -- the address
    account_id BLOB NOT NULL,       -- associated serialized account ID

    PRIMARY KEY (address)
) WITHOUT ROWID, STRICT;

CREATE INDEX idx_addresses_account_id ON addresses(account_id);

-- ── SMT forest ───────────────────────────────────────────────────────────

-- Latest tree metadata per lineage. There is one lineage per account vault, one per storage map
-- slot, and one for the code tree. The version of an account lineage is the forest revision that
-- produced it. The version of the code tree increases by one for each mutation.
CREATE TABLE forest_trees (
    lineage     BLOB NOT NULL,     -- 32-byte lineage identifier
    version     INTEGER NOT NULL,  -- latest tree version
    root        BLOB NOT NULL,     -- serialized root word of the latest tree
    entry_count INTEGER NOT NULL,  -- number of key-value entries in the latest tree

    PRIMARY KEY (lineage)
) WITHOUT ROWID, STRICT;

-- Key-value entries of the latest tree of each lineage.
CREATE TABLE forest_entries (
    lineage       BLOB NOT NULL,     -- lineage the entry belongs to
    key           BLOB NOT NULL,     -- serialized SMT key word
    value         BLOB NOT NULL,     -- serialized SMT value word
    leaf_position INTEGER NOT NULL,  -- SMT leaf index of the key (bit-preserved u64)

    PRIMARY KEY (lineage, key)
) WITHOUT ROWID, STRICT;

-- Groups the entries of one SMT leaf so witness reads can load a single leaf without scanning
-- the lineage. Covering (it includes key and value) so the query planner picks it over the
-- primary key even without collected statistics.
CREATE INDEX idx_forest_entries_leaf ON forest_entries(lineage, leaf_position, key, value);

-- Inner nodes of the latest tree of each lineage, packed as 8-level subtree blobs (the same
-- layout as miden-crypto's persistent forest backend). A subtree rooted at depth D stores the
-- inner nodes at depths D..D+7; valid root depths are 0, 8, ..., 56. Only non-empty subtrees
-- are stored. The table has a rowid because key lookups in a WITHOUT ROWID table are slow when the
-- rows hold large blobs.
CREATE TABLE forest_subtrees (
    lineage  BLOB NOT NULL,     -- lineage the subtree belongs to
    depth    INTEGER NOT NULL,  -- depth of the subtree root
    position INTEGER NOT NULL,  -- position of the subtree root at that depth (bit-preserved u64)
    data     BLOB NOT NULL,     -- serialized subtree (bitmap plus non-empty child hashes)

    PRIMARY KEY (lineage, depth, position)
) STRICT;

-- Global counter for the version numbers of account lineages. It has a single row (id = 0); every
-- mutation of an account lineage atomically takes the next value, so committed versions always
-- increase and are never reused. The code tree does not use this counter.
CREATE TABLE forest_revision (
    id           INTEGER NOT NULL CHECK (id = 0),
    next_version INTEGER NOT NULL,

    PRIMARY KEY (id)
) STRICT;

INSERT INTO forest_revision (id, next_version) VALUES (0, 1);

-- ── PSWAP lineages ───────────────────────────────────────────────────────

-- One row for each PSWAP order that the client tracks. `record` holds the full lineage record. The
-- other columns repeat the record fields that the queries filter on.
CREATE TABLE pswap_lineages (
    order_id            INTEGER NOT NULL,  -- order ID, a u64 stored as i64
    creator_account_id  BLOB NOT NULL,     -- serialized account ID of the order creator
    current_tip_note_id BLOB NOT NULL,     -- serialized note ID of the current tip
    state               INTEGER NOT NULL,  -- lineage state (0 = Active, 1 = FullyFilled, 2 = Reclaimed)
    record              BLOB NOT NULL,     -- protobuf PswapLineageRecord

    PRIMARY KEY (order_id),
    CONSTRAINT pswap_lineage_state_is_valid CHECK (state IN (0, 1, 2))
) WITHOUT ROWID, STRICT;
CREATE INDEX idx_pswap_lineages_creator_account_id ON pswap_lineages(creator_account_id);

-- The client resolves the tip of an active lineage only. Two active lineages cannot share a tip.
CREATE UNIQUE INDEX idx_pswap_lineages_active_tip ON pswap_lineages(current_tip_note_id) WHERE state = 0;

-- ── Code registry ────────────────────────────────────────────────────────

-- The MAST forests of the code registry. The table holds each forest once, also when the forest
-- has many procedures. The table has a rowid because key lookups in a WITHOUT ROWID table are slow
-- when the rows hold large blobs.
CREATE TABLE code_mast_forests (
    commitment BLOB NOT NULL,  -- MastForest::commitment()
    mast       BLOB NOT NULL,  -- serialized MastForest

    PRIMARY KEY (commitment)
) STRICT;

-- The procedures of the code registry and the forest that holds each one.
CREATE TABLE code_procedures (
    procedure_root BLOB NOT NULL,  -- serialized procedure root
    commitment     BLOB NOT NULL,  -- commitment of the forest that holds the procedure

    PRIMARY KEY (procedure_root),
    FOREIGN KEY (commitment) REFERENCES code_mast_forests(commitment)
) WITHOUT ROWID, STRICT;
