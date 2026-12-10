//! Certificates, roles and enrollment strings. This crate hides all cryptography: callers never
//! see the certificate libraries, and no other crate builds a TLS setting. It creates a mainframe
//! authority, issues a certificate for a public key and a role, builds the TLS settings for a
//! server or client, tells the role of the peer on a connection, and encodes and decodes an
//! enrollment string.
