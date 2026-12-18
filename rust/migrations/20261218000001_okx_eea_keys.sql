-- PLAN-okx-eea D3: the OKX keys that authenticate on OKX's EEA host (keys made on my.okx.com); no row is the global host.
-- Written by the key check's verdict, cleared when the key's material is replaced; goes with its key. Rust-only: 2.x
-- never trades OKX.
CREATE TABLE okx_eea_keys (
  api_key_id INTEGER PRIMARY KEY REFERENCES api_keys (id) ON DELETE CASCADE
);
