//! Provider sign-in and credential renewal owned independently of clients.
pub mod aws;
pub mod azure;
pub mod chatgpt;
mod https_client;
pub mod key;
mod loopback_callback;
pub mod openrouter;
pub mod profile_files;
pub mod profile_security;
pub mod vault;
pub mod vertex;

pub mod watsonx;
