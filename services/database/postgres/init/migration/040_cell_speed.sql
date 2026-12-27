CREATE TABLE IF NOT EXISTS stats.cell_speed_hourly (
  hour       timestamptz      NOT NULL,
  h3_r9      bigint           NOT NULL,
  source     text             NOT NULL,
  route_type smallint         NOT NULL,
  samples    integer          NOT NULL,
  distance_m double precision NOT NULL,
  seconds    double precision NOT NULL,  -- speed = distance_m / seconds
  PRIMARY KEY (hour, h3_r9, source, route_type)
);
GRANT USAGE ON SCHEMA stats TO projectt_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON stats.cell_speed_hourly TO projectt_worker;
