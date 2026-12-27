CREATE TABLE IF NOT EXISTS ref.stop_h3 (
  stop_id text   PRIMARY KEY,
  source  text   NOT NULL,
  h3_r8   bigint NOT NULL,
  h3_r9   bigint NOT NULL,
  h3_r10  bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS stop_h3_r8_idx     ON ref.stop_h3 (h3_r8);
CREATE INDEX IF NOT EXISTS stop_h3_r9_idx     ON ref.stop_h3 (h3_r9);
CREATE INDEX IF NOT EXISTS stop_h3_source_idx ON ref.stop_h3 (source);
GRANT SELECT, INSERT, UPDATE, DELETE ON ref.stop_h3 TO projectt_worker;
