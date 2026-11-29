CREATE EXTENSION IF NOT EXISTS timescaledb;
CREATE TABLE emonth (time timestamptz NOT NULL, temperature double precision);
SELECT create_hypertable('emonth','time');
INSERT INTO emonth VALUES (now(),19.5);
CREATE TABLE zigbee (time timestamptz, device text, temperature double precision);
INSERT INTO zigbee VALUES (now(),'aldora_temp_humid',20.0);
CREATE TABLE multical (time timestamptz, dhw_t1 double precision);
INSERT INTO multical VALUES (now(),44);
CREATE TABLE dhw (time timestamptz, remaining_litres double precision);
INSERT INTO dhw VALUES (now(),180);
SELECT pilot_trial.open_period('vaillant',now()-interval '1 minute','fixture: verified baseline',true);

CREATE TABLE adaptive_heating_mvp (
    time timestamptz NOT NULL, mode text NOT NULL, action text, tariff text,
    leather_temp_c float8,aldora_temp_c float8,outside_temp_c float8,
    hwc_storage_temp_c float8,dhw_t1_c float8,battery_soc_pct float8,
    battery_power_w float8,battery_home_w float8,battery_headroom_to_next_cosy_kwh float8,
    battery_adequate_to_next_cosy float8,compressor_util float8,elec_consumption_w float8,
    yield_power_kw float8,flow_desired_c float8,flow_actual_c float8,return_actual_c float8,
    curve_before float8,curve_after float8,target_flow_c float8,forecast_outside_c float8,
    forecast_solar_w_m2 float8,model_required_mwt float8,model_required_flow float8,model_required_curve float8);
