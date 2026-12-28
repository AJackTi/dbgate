//! Client of Oracle Database and port of the plugin.
//!
//! The network protocol (TNS and TTC) isn't documented, its implementation follows the thin mode of node-oracledb
//! (https://github.com/oracle/node-oracledb, files lib/thin and lib/impl/datahandlers). Copyright (c) 2022, 2025,
//! Oracle and/or its affiliates, dual-licensed under the Universal Permissive License 1.0 and Apache License 2.0,
//! see https://oss.oracle.com/licenses/upl.

mod analyser;
mod auth;
mod client;
pub mod driver;
mod json;
mod protocol;
mod rows;
mod statement;
mod types;
