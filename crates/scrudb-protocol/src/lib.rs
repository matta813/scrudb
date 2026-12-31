//! Wire protocol, authentication, TLS, RBAC, REPL, HTTP contract, and connection
//! management primitives for `scrudb`.

pub mod auth;
pub mod conn;
pub mod copy;
pub mod http;
pub mod pgwire;
pub mod rbac;
pub mod repl;
