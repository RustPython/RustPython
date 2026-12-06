// spell-checker: ignore ssleof aesccm aesgcm capath getblocking setblocking ENDTLS TLSEXT ktls sigalgs rsae mldsa

//! Pure Rust SSL/TLS implementation using rustls
//!
//! This module provides SSL/TLS support without requiring C dependencies.
//! It implements the Python ssl module API using:
//! - rustls: TLS protocol implementation
//! - x509-parser: Certificate parsing
//! - ring: Cryptographic primitives
//!
//! DO NOT add openssl dependency here.
//!
//! Warning: This library contains AI-generated code and comments. Do not trust any code or comment without verification. Please have a qualified expert review the code and remove this notice after review.

// Certificate operations module (parsing, validation, conversion)
mod cert;

// OpenSSL compatibility layer (abstracts rustls operations)
mod compat;

// SSL exception types (shared with openssl backend)
mod error;

mod handshake;
mod keylog;
mod msg;

pub use rustpython_host_env::ssl::{chain, cipher, oid, providers};

#[cfg(target_arch = "wasm32")]
mod sock_wait_stub {
    use rustpython_vm::{PyRef, VirtualMachine, builtins::PyOSError};

    #[derive(Copy, Clone)]
    pub(crate) enum SockWaitKind {
        Read,
        Write,
        #[allow(dead_code, reason = "kept in lockstep with the native wait kinds")]
        Connect,
    }

    pub(crate) fn timeout_error_msg(vm: &VirtualMachine, msg: String) -> PyRef<PyOSError> {
        vm.new_os_subtype_error(vm.ctx.exceptions.timeout_error.to_owned(), None, msg)
    }
}

pub(crate) use _ssl::module_def;

#[allow(non_snake_case)]
#[allow(non_upper_case_globals)]
#[pymodule(with(error::ssl_error))]
mod _ssl {
    use crate::{
        common::{
            hash::PyHash,
            lock::{PyMutex, PyRwLock},
        },
        vm::{
            AsObject, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, TryFromObject,
            VirtualMachine,
            builtins::{
                PyBaseExceptionRef, PyBytesRef, PyListRef, PyStrRef, PyType, PyTypeRef,
                PyUtf8StrRef, PyWeak,
            },
            convert::IntoPyException,
            function::{
                ArgBytesLike, ArgIndex, ArgIntoBool, ArgIntoFloat, ArgMemoryBuffer,
                ArgStrOrBytesLike, Either, FsPath, FuncArgs, OptionalArg, PyComparisonValue,
                PySetterValue,
            },
            stdlib::_warnings,
            types::{Comparable, Constructor, PyComparisonOp},
        },
    };

    #[cfg(target_arch = "wasm32")]
    use super::sock_wait_stub::{SockWaitKind, timeout_error_msg};
    #[cfg(not(target_arch = "wasm32"))]
    use crate::socket::{PySocket, SockWaitKind, sock_wait, timeout_error_msg};

    // Import error types used in this module (others are exposed via pymodule(with(...)))
    use super::error::{
        PySSLEOFError, PySSLError, PySSLWantReadError, PySSLWantWriteError, create_ssl_eof_error,
        create_ssl_want_read_error, create_ssl_want_write_error, create_ssl_zero_return_error,
    };
    use alloc::sync::Arc;
    use core::{
        hash::{Hash, Hasher},
        hint::cold_path,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };
    use rustpython_vm::exceptions;
    use std::{
        collections::{HashMap, hash_map::DefaultHasher},
        time::SystemTime,
    };

    // Rustls imports
    use parking_lot::RwLock as ParkingRwLock;
    use pem_rfc7468::{LineEnding, encode_string};
    use rustls::{
        ClientConnection, Connection, HandshakeKind, RootCertStore,
        crypto::SupportedKxGroup,
        pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName},
        server::{Accepted, ResolvesServerCert},
        sign::CertifiedKey,
    };
    use rustpython_host_env::ssl::{
        CapturingClientSessionStore, ClientSessionKind, RecordCursor, SessionCache, SessionData,
        TlsConnection,
    };

    // Bound rustls' internal staging and nonblocking socket writes. MemoryBIO
    // writes drain these chunks into the caller-owned outgoing BIO.
    const TLS_IO_BUFFER_LIMIT: Option<usize> = Some(4 * 1024);

    // Import certificate operations module
    use super::cert;
    use rustpython_host_env::ssl::{
        chain::{self, VerifiedChainBuilder},
        cipher, oid,
        providers::CryptoExt,
    };

    // Import compat module (OpenSSL compatibility layer)
    use super::compat::{
        ClientConfigOptions, MultiCertResolver, ProtocolSettings, ServerConfigOptions, SslError,
        create_client_config, create_server_config, curve_name_to_kx_group, is_blocking_io_error,
        ssl_do_handshake,
    };

    use super::handshake::TlsState;

    // Type aliases for better readability
    // Additional type alias for certificate/key pairs (SessionCache defined below)

    /// Certificate and private key pair used in SSL contexts
    type CertKeyPair = (Arc<CertifiedKey>, PrivateKeyDer<'static>);
    type CapathStamp = (String, Option<SystemTime>);
    type CapathCache = (Vec<CapathStamp>, Arc<Vec<Vec<u8>>>);

    #[derive(Debug, Default)]
    struct CapathState {
        directories: Vec<String>,
        cache: Option<CapathCache>,
    }

    // Constants matching Python ssl module

    // SSL/TLS Protocol versions
    #[pyattr]
    const PROTOCOL_TLS: i32 = rustpython_host_env::ssl::PROTOCOL_TLS; // Auto-negotiate best version
    #[pyattr]
    const PROTOCOL_SSLv23: i32 = PROTOCOL_TLS; // Alias for PROTOCOL_TLS
    #[pyattr]
    const PROTOCOL_TLS_CLIENT: i32 = rustpython_host_env::ssl::PROTOCOL_TLS_CLIENT;
    #[pyattr]
    const PROTOCOL_TLS_SERVER: i32 = rustpython_host_env::ssl::PROTOCOL_TLS_SERVER;

    // Note: rustls doesn't support TLS 1.0/1.1 for security reasons
    // These are defined for API compatibility but will raise errors if used
    #[pyattr]
    const PROTOCOL_TLSv1: i32 = rustpython_host_env::ssl::PROTOCOL_TLSV1;
    #[pyattr]
    const PROTOCOL_TLSv1_1: i32 = rustpython_host_env::ssl::PROTOCOL_TLSV1_1;
    #[pyattr]
    const PROTOCOL_TLSv1_2: i32 = rustpython_host_env::ssl::PROTOCOL_TLSV1_2;
    #[pyattr]
    const PROTOCOL_TLSv1_3: i32 = rustpython_host_env::ssl::PROTOCOL_TLSV1_3;

    #[pyattr]
    use rustpython_host_env::ssl::{
        PROTO_MAXIMUM_SUPPORTED, PROTO_MINIMUM_SUPPORTED, PROTO_SSL3 as PROTO_SSLv3,
        PROTO_TLSV1 as PROTO_TLSv1, PROTO_TLSV1_1 as PROTO_TLSv1_1, PROTO_TLSV1_2 as PROTO_TLSv1_2,
        PROTO_TLSV1_3 as PROTO_TLSv1_3,
    };

    // Internal constants for rustls actual supported versions
    // rustls only supports TLS 1.2 and TLS 1.3
    const MINIMUM_VERSION: i32 = PROTO_TLSv1_2; // 0x0303
    const MAXIMUM_VERSION: i32 = PROTO_TLSv1_3; // 0x0304

    // Buffer sizes and limits (OpenSSL/CPython compatibility)
    const PEM_BUFSIZE: usize = 1024;
    pub(crate) const SSL3_RT_MAX_PACKET_SIZE: usize =
        rustpython_host_env::ssl::SSL3_RT_MAX_PACKET_SIZE;
    const SSL_SESSION_CACHE_SIZE: usize = rustpython_host_env::ssl::SESSION_CACHE_SIZE;

    // Certificate verification modes
    #[pyattr]
    const CERT_NONE: i32 = rustpython_host_env::ssl::CERT_NONE;
    #[pyattr]
    const CERT_OPTIONAL: i32 = rustpython_host_env::ssl::CERT_OPTIONAL;
    #[pyattr]
    const CERT_REQUIRED: i32 = rustpython_host_env::ssl::CERT_REQUIRED;

    // SSL Verification Flags / Certificate requirements
    #[pyattr]
    const VERIFY_DEFAULT: i32 = rustpython_host_env::ssl::VERIFY_DEFAULT;
    #[pyattr]
    const VERIFY_CRL_CHECK_LEAF: i32 = rustpython_host_env::ssl::VERIFY_CRL_CHECK_LEAF;
    #[pyattr]
    const VERIFY_CRL_CHECK_CHAIN: i32 = rustpython_host_env::ssl::VERIFY_CRL_CHECK_CHAIN;
    // VERIFY_X509_STRICT flag for RFC 5280 strict compliance
    // When set, performs additional validation including AKI extension checks
    #[pyattr]
    pub(crate) const VERIFY_X509_STRICT: i32 = rustpython_host_env::ssl::VERIFY_X509_STRICT;
    #[pyattr]
    const VERIFY_ALLOW_PROXY_CERTS: i32 = rustpython_host_env::ssl::VERIFY_ALLOW_PROXY_CERTS;
    #[pyattr]
    const VERIFY_X509_TRUSTED_FIRST: i32 = rustpython_host_env::ssl::VERIFY_X509_TRUSTED_FIRST;
    // VERIFY_X509_PARTIAL_CHAIN flag for partial chain validation
    // When set, accept certificates if any certificate in the chain is in the trust store
    // (not just root CAs). This matches OpenSSL's X509_V_FLAG_PARTIAL_CHAIN behavior.
    #[pyattr]
    pub(crate) const VERIFY_X509_PARTIAL_CHAIN: i32 =
        rustpython_host_env::ssl::VERIFY_X509_PARTIAL_CHAIN;
    #[pyattr]
    const HOSTFLAG_NEVER_CHECK_SUBJECT: i32 =
        rustpython_host_env::ssl::HOSTFLAG_NEVER_CHECK_SUBJECT;

    #[pyattr]
    use rustpython_host_env::ssl::{
        OP_ALL, OP_CIPHER_SERVER_PREFERENCE, OP_ENABLE_MIDDLEBOX_COMPAT, OP_IGNORE_UNEXPECTED_EOF,
        OP_LEGACY_SERVER_CONNECT, OP_NO_COMPRESSION, OP_NO_RENEGOTIATION, OP_NO_SSLv2, OP_NO_SSLv3,
        OP_NO_TICKET, OP_NO_TLSV1 as OP_NO_TLSv1, OP_NO_TLSV1_1 as OP_NO_TLSv1_1,
        OP_NO_TLSV1_2 as OP_NO_TLSv1_2, OP_NO_TLSV1_3 as OP_NO_TLSv1_3, OP_SINGLE_DH_USE,
        OP_SINGLE_ECDH_USE,
    };

    #[pyattr]
    use rustpython_host_env::ssl::{
        ALERT_DESCRIPTION_ACCESS_DENIED, ALERT_DESCRIPTION_BAD_CERTIFICATE,
        ALERT_DESCRIPTION_BAD_CERTIFICATE_HASH_VALUE,
        ALERT_DESCRIPTION_BAD_CERTIFICATE_STATUS_RESPONSE, ALERT_DESCRIPTION_BAD_RECORD_MAC,
        ALERT_DESCRIPTION_CERTIFICATE_EXPIRED, ALERT_DESCRIPTION_CERTIFICATE_REQUIRED,
        ALERT_DESCRIPTION_CERTIFICATE_REVOKED, ALERT_DESCRIPTION_CERTIFICATE_UNKNOWN,
        ALERT_DESCRIPTION_CERTIFICATE_UNOBTAINABLE, ALERT_DESCRIPTION_CLOSE_NOTIFY,
        ALERT_DESCRIPTION_DECODE_ERROR, ALERT_DESCRIPTION_DECOMPRESSION_FAILURE,
        ALERT_DESCRIPTION_DECRYPT_ERROR, ALERT_DESCRIPTION_DECRYPTION_FAILED,
        ALERT_DESCRIPTION_EXPORT_RESTRICTION, ALERT_DESCRIPTION_HANDSHAKE_FAILURE,
        ALERT_DESCRIPTION_ILLEGAL_PARAMETER, ALERT_DESCRIPTION_INAPPROPRIATE_FALLBACK,
        ALERT_DESCRIPTION_INSUFFICIENT_SECURITY, ALERT_DESCRIPTION_INTERNAL_ERROR,
        ALERT_DESCRIPTION_MISSING_EXTENSION, ALERT_DESCRIPTION_NO_APPLICATION_PROTOCOL,
        ALERT_DESCRIPTION_NO_CERTIFICATE, ALERT_DESCRIPTION_NO_RENEGOTIATION,
        ALERT_DESCRIPTION_PROTOCOL_VERSION, ALERT_DESCRIPTION_RECORD_OVERFLOW,
        ALERT_DESCRIPTION_UNEXPECTED_MESSAGE, ALERT_DESCRIPTION_UNKNOWN_CA,
        ALERT_DESCRIPTION_UNKNOWN_PSK_IDENTITY, ALERT_DESCRIPTION_UNRECOGNIZED_NAME,
        ALERT_DESCRIPTION_UNSUPPORTED_CERTIFICATE, ALERT_DESCRIPTION_UNSUPPORTED_EXTENSION,
        ALERT_DESCRIPTION_USER_CANCELLED,
    };

    // `ssl.py` still requires OpenSSL-shaped numeric compatibility fields even
    // for non-OpenSSL TLS providers. Keep them in the supported 3.x ABI range,
    // but report the actual rustls/AWS-LC backend in the human-readable string.
    #[pyattr]
    const OPENSSL_VERSION_NUMBER: i32 = 0x30300000;
    #[pyattr]
    const OPENSSL_VERSION: &str = "OpenSSL 3.3.0-compatible (AWS-LC/rustls 0.23)";
    #[pyattr]
    const OPENSSL_VERSION_INFO: (i32, i32, i32, i32, i32) = (3, 3, 0, 0, 15);
    #[pyattr]
    const _OPENSSL_API_VERSION: (i32, i32, i32, i32, i32) = (3, 3, 0, 0, 15);

    #[pyattr(once)]
    fn _DEFAULT_CIPHERS(_vm: &VirtualMachine) -> String {
        cipher::default_cipher_string()
    }

    // Has features
    #[pyattr]
    const HAS_SNI: bool = true;
    #[pyattr]
    const HAS_TLS_UNIQUE: bool = true;
    #[pyattr]
    const HAS_ECDH: bool = true;
    #[pyattr]
    const HAS_NPN: bool = false; // Deprecated, use ALPN
    #[pyattr]
    const HAS_ALPN: bool = true;
    #[pyattr]
    const HAS_PSK: bool = false; // PSK not supported in rustls
    #[pyattr]
    const HAS_PSK_TLS13: bool = false; // External PSK callbacks are not supported.
    #[pyattr]
    const HAS_SSLv2: bool = false;
    #[pyattr]
    const HAS_SSLv3: bool = false;
    #[pyattr]
    const HAS_TLSv1: bool = false; // Not supported for security
    #[pyattr]
    const HAS_TLSv1_1: bool = false; // Not supported for security
    #[pyattr]
    const HAS_TLSv1_2: bool = true; // rustls supports TLS 1.2
    #[pyattr]
    const HAS_TLSv1_3: bool = true;
    #[pyattr]
    const HAS_PHA: bool = false; // Post-Handshake Auth not supported in rustls

    #[pyattr]
    use rustpython_host_env::ssl::{ENCODING_DER, ENCODING_PEM, ENCODING_PEM_AUX};

    /// Validate server hostname for TLS SNI.
    fn validate_hostname(hostname: &str, vm: &VirtualMachine) -> PyResult<()> {
        use rustpython_host_env::ssl::HostnameError;
        match rustpython_host_env::ssl::validate_hostname(hostname) {
            Ok(()) => Ok(()),
            Err(HostnameError::EmbeddedNul) => {
                cold_path();
                Err(exceptions::nul_char_type_error(vm))
            }
            Err(error) => Err(vm.new_value_error(error.message().to_owned())),
        }
    }

    /// Parse `[len][proto]...` the way `ssl.py` hands it to `_set_alpn_protocols`.
    fn parse_length_prefixed_alpn(bytes: &[u8], vm: &VirtualMachine) -> PyResult<Vec<Vec<u8>>> {
        rustpython_host_env::ssl::parse_length_prefixed_alpn(bytes)
            .map_err(|error| vm.new_value_error(error.0))
    }

    // SSLContext - manages TLS configuration
    #[pyattr]
    #[pyclass(name = "_SSLContext", module = "_ssl", traverse)]
    #[derive(Debug, PyPayload)]
    struct PySSLContext {
        #[pytraverse(skip)]
        context_identity: Arc<()>,
        #[pytraverse(skip)]
        policy_identity: PyRwLock<Arc<()>>,
        #[pytraverse(skip)]
        protocol: i32,
        #[pytraverse(skip)]
        check_hostname: PyRwLock<bool>,
        #[pytraverse(skip)]
        host_flags: PyRwLock<i32>,
        #[pytraverse(skip)]
        verify_mode: PyRwLock<i32>,
        #[pytraverse(skip)]
        verify_flags: PyRwLock<i32>,
        // Rustls configuration (built lazily)
        #[pytraverse(skip)]
        server_config: PyRwLock<Option<(Arc<()>, chain::ServerConfig)>>,
        // Certificate store
        #[pytraverse(skip)]
        root_certs: PyRwLock<RootCertStore>,
        // Store full CA certificates for get_ca_certs()
        // RootCertStore only keeps TrustAnchors, not full certificates
        #[pytraverse(skip)]
        ca_certs_der: PyRwLock<Vec<Vec<u8>>>,
        // OpenSSL-style hashed CA directories, materialized when a connection
        // needs an immutable rustls configuration.
        #[pytraverse(skip)]
        capath_state: PyRwLock<CapathState>,
        // Certificate Revocation Lists for CRL checking
        #[pytraverse(skip)]
        crls: PyRwLock<Vec<CertificateRevocationListDer<'static>>>,
        // Server certificate/key pairs (supports multiple for RSA+ECC dual mode)
        // OpenSSL allows multiple cert/key pairs to be loaded, and selects the appropriate
        // one based on client capabilities during handshake
        // Stored as (CertifiedKey, PrivateKeyDer) to support both server and client usage
        #[pytraverse(skip)]
        cert_keys: PyRwLock<Vec<CertKeyPair>>,
        // Options
        #[pytraverse(skip)]
        options: PyRwLock<i32>,
        // ALPN protocols
        #[pytraverse(skip)]
        alpn_protocols: PyRwLock<Vec<Vec<u8>>>,
        // TLS 1.3 features
        #[pytraverse(skip)]
        post_handshake_auth: PyRwLock<bool>,
        #[pytraverse(skip)]
        num_tickets: PyRwLock<i32>,
        // Protocol version limits
        #[pytraverse(skip)]
        minimum_version: PyRwLock<i32>,
        #[pytraverse(skip)]
        maximum_version: PyRwLock<i32>,
        // SNI callback for server-side (contains PyObjectRef - needs GC tracking)
        sni_callback: PyRwLock<Option<PyObjectRef>>,
        // Message callback for debugging (contains PyObjectRef - needs GC tracking)
        msg_callback: PyRwLock<Option<PyObjectRef>>,
        keylog_filename: PyRwLock<Option<PyObjectRef>>,
        #[pytraverse(skip)]
        key_log: Arc<super::keylog::KeyLog>,
        // Explicit key exchange groups, shared by set_groups and set_ecdh_curve.
        #[pytraverse(skip)]
        kx_groups: PyRwLock<Option<Vec<&'static dyn SupportedKxGroup>>>,
        #[pytraverse(skip)]
        server_sigalgs: PyRwLock<Option<Vec<rustls::SignatureScheme>>>,
        // Certificate statistics for cert_store_stats()
        #[pytraverse(skip)]
        ca_cert_count: PyRwLock<usize>, // Number of CA certificates
        #[pytraverse(skip)]
        x509_cert_count: PyRwLock<usize>, // Total number of certificates
        // Session management
        #[pytraverse(skip)]
        client_session_cache: SessionCache,
        // Rustls server session store for server-side session resumption
        #[pytraverse(skip)]
        rustls_server_session_store: Arc<rustls::server::ServerSessionMemoryCache>,
        // Shared ticketer for TLS 1.2 session tickets
        #[pytraverse(skip)]
        server_ticketer: Arc<dyn rustls::server::ProducesTickets>,
        // Server-side session statistics
        #[pytraverse(skip)]
        accept_count: AtomicUsize, // Total number of accepts
        #[pytraverse(skip)]
        session_hits: AtomicUsize, // Number of session reuses
        // Cipher suite selection
        /// Selected cipher suites (None = use all rustls defaults)
        #[pytraverse(skip)]
        selected_ciphers: PyRwLock<Option<Vec<rustls::SupportedCipherSuite>>>,
        /// Key exchange groups a SUITEB* cipher string pinned (RFC 6460)
        #[pytraverse(skip)]
        suite_b_kx_groups: PyRwLock<Option<Vec<&'static dyn SupportedKxGroup>>>,
    }

    #[derive(FromArgs)]
    struct WrapSocketArgs {
        sock: PyObjectRef,
        server_side: ArgIntoBool,
        #[pyarg(any, optional)]
        server_hostname: Option<PyUtf8StrRef>,
        #[pyarg(named, optional)]
        owner: Option<PyObjectRef>,
        #[pyarg(named, optional)]
        session: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct WrapBioArgs {
        incoming: PyRef<PyMemoryBIO>,
        outgoing: PyRef<PyMemoryBIO>,
        server_side: ArgIntoBool,
        #[pyarg(any, optional)]
        server_hostname: Option<PyUtf8StrRef>,
        #[pyarg(named, optional)]
        owner: Option<PyObjectRef>,
        #[pyarg(named, optional)]
        session: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct LoadVerifyLocationsArgs {
        #[pyarg(any, optional, error_msg = "path should be a str or bytes")]
        cafile: Option<Either<PyStrRef, ArgBytesLike>>,
        #[pyarg(any, optional, error_msg = "path should be a str or bytes")]
        capath: Option<Either<PyStrRef, ArgBytesLike>>,
        #[pyarg(any, optional, error_msg = "cadata should be a str or bytes")]
        cadata: Option<Either<PyStrRef, ArgBytesLike>>,
    }

    #[derive(FromArgs)]
    struct LoadCertChainArgs {
        #[pyarg(any, error_msg = "path should be a str or bytes")]
        certfile: Either<PyStrRef, ArgBytesLike>,
        #[pyarg(any, optional, error_msg = "path should be a str or bytes")]
        keyfile: Option<Either<PyStrRef, ArgBytesLike>>,
        #[pyarg(any, optional)]
        password: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct GetCertArgs {
        #[pyarg(positional, default = ArgIntoBool::FALSE)]
        der: ArgIntoBool,
    }

    #[derive(FromArgs)]
    struct GetCaCertsArgs {
        #[pyarg(any, default = ArgIntoBool::FALSE)]
        binary_form: ArgIntoBool,
    }

    #[pyclass(with(Constructor), flags(BASETYPE))]
    impl PySSLContext {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<Self>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(Self::repr_str(zelf, vm)))
        }

        fn invalidate_policy(&self) {
            // Old SSLSession configurations must never override later policy.
            // Replace the identity after mutation so concurrent snapshots also
            // become ineligible for resumption once that mutation completes.
            *self.policy_identity.write() = Arc::new(());
            *self.server_config.write() = None;
        }

        fn warn_deprecated_tls_version(version: i32, vm: &VirtualMachine) -> PyResult<()> {
            let version_name = match version {
                PROTO_SSLv3 => Some("SSLv3"),
                PROTO_TLSv1 => Some("TLSv1"),
                PROTO_TLSv1_1 => Some("TLSv1_1"),
                _ => None,
            };
            if let Some(version_name) = version_name {
                _warnings::warn(
                    vm.ctx.exceptions.deprecation_warning,
                    format!("ssl.TLSVersion.{version_name} is deprecated"),
                    2,
                    vm,
                )?;
            }
            Ok(())
        }

        // Helper method to convert DER certificate bytes to Python dict
        fn cert_der_to_dict(&self, vm: &VirtualMachine, cert_der: &[u8]) -> PyResult<PyObjectRef> {
            cert::cert_der_to_dict_helper(vm, cert_der)
        }

        fn add_verify_dir(&self, directory: String) {
            let mut capath_state = self.capath_state.write();
            if capath_state
                .directories
                .iter()
                .any(|known| known == &directory)
            {
                return;
            }
            capath_state.directories.push(directory);
            capath_state.cache = None;
            drop(capath_state);
            self.invalidate_policy();
        }

        fn capath_certificates(&self) -> Arc<Vec<Vec<u8>>> {
            let directories = self.capath_state.read().directories.clone();
            if directories.is_empty() {
                return Arc::new(Vec::new());
            }

            let stamps = directories
                .iter()
                .map(|directory| {
                    let modified = rustpython_host_env::fs::metadata(directory)
                        .and_then(|metadata| metadata.modified())
                        .ok();
                    (directory.clone(), modified)
                })
                .collect::<Vec<_>>();
            if let Some((cached_stamps, certificates)) = self.capath_state.read().cache.as_ref()
                && cached_stamps == &stamps
            {
                return certificates.clone();
            }

            let mut store = RootCertStore::empty();
            let mut certificates = Vec::new();
            let mut loader = cert::CertLoader::new(&mut store, &mut certificates);
            for directory in &directories {
                let _ = loader.load_from_dir(directory);
            }
            let certificates = Arc::new(certificates);

            let mut capath_state = self.capath_state.write();
            if capath_state.directories == directories {
                capath_state.cache = Some((stamps, certificates.clone()));
            }
            certificates
        }

        fn verification_roots(&self) -> (RootCertStore, Vec<Vec<u8>>) {
            let mut root_store = self.root_certs.read().clone();
            let mut ca_certs_der = self.ca_certs_der.read().clone();
            for certificate in self.capath_certificates().iter() {
                let _ = root_store.add(certificate.clone().into());
                if !ca_certs_der.iter().any(|known| known == certificate) {
                    ca_certs_der.push(certificate.clone());
                }
            }
            (root_store, ca_certs_der)
        }

        #[pygetset]
        fn check_hostname(zelf: &Py<Self>) -> bool {
            *zelf.check_hostname.read()
        }

        #[pygetset(setter)]
        fn set_check_hostname(
            zelf: &Py<Self>,
            value: PySetterValue<ArgIntoBool>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'check_hostname' cannot be deleted")
            })?;
            let value = value.into_bool();
            *zelf.check_hostname.write() = value;
            // When check_hostname is enabled, ensure verify_mode is at least CERT_REQUIRED
            if value {
                let current_verify_mode = *zelf.verify_mode.read();
                if current_verify_mode == CERT_NONE {
                    *zelf.verify_mode.write() = CERT_REQUIRED;
                }
            }
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn _host_flags(zelf: &Py<Self>) -> u32 {
            *zelf.host_flags.read() as u32
        }

        #[pygetset(setter)]
        fn set__host_flags(
            zelf: &Py<Self>,
            value: PySetterValue<ArgIndex>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute '_host_flags' cannot be deleted")
            })?;
            let value = value.as_unsigned_bitfield::<32>(vm)? as i32;
            *zelf.host_flags.write() = value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn verify_mode(zelf: &Py<Self>) -> i32 {
            *zelf.verify_mode.read()
        }

        #[pygetset(setter)]
        fn set_verify_mode(
            zelf: &Py<Self>,
            mode: PySetterValue<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let mode = mode.ok_or_else(|| {
                vm.new_attribute_error("attribute 'verify_mode' cannot be deleted")
            })?;
            if !(CERT_NONE..=CERT_REQUIRED).contains(&mode) {
                return Err(vm.new_value_error("invalid verify mode"));
            }
            // Cannot set CERT_NONE when check_hostname is enabled
            if mode == CERT_NONE && *zelf.check_hostname.read() {
                return Err(vm.new_value_error(
                    "Cannot set verify_mode to CERT_NONE when check_hostname is enabled",
                ));
            }
            *zelf.verify_mode.write() = mode;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn protocol(zelf: &Py<Self>) -> i32 {
            zelf.protocol
        }

        #[pygetset]
        fn verify_flags(zelf: &Py<Self>) -> i32 {
            *zelf.verify_flags.read()
        }

        #[pygetset(setter)]
        fn set_verify_flags(
            zelf: &Py<Self>,
            value: PySetterValue<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'verify_flags' cannot be deleted")
            })?;
            *zelf.verify_flags.write() = value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn post_handshake_auth(zelf: &Py<Self>) -> bool {
            *zelf.post_handshake_auth.read()
        }

        #[pygetset(setter)]
        fn set_post_handshake_auth(
            zelf: &Py<Self>,
            value: PySetterValue<ArgIntoBool>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'post_handshake_auth' cannot be deleted")
            })?;
            let value = value.into_bool();
            *zelf.post_handshake_auth.write() = value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn num_tickets(zelf: &Py<Self>) -> i32 {
            *zelf.num_tickets.read()
        }

        #[pygetset(setter)]
        fn set_num_tickets(
            zelf: &Py<Self>,
            value: PySetterValue<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'num_tickets' cannot be deleted")
            })?;
            if value < 0 {
                return Err(vm.new_value_error("num_tickets must be a non-negative integer"));
            }
            if zelf.protocol != PROTOCOL_TLS_SERVER {
                return Err(
                    vm.new_value_error("num_tickets can only be set on server-side contexts")
                );
            }
            *zelf.num_tickets.write() = value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn options(zelf: &Py<Self>) -> i32 {
            *zelf.options.read()
        }

        #[pygetset(setter)]
        fn set_options(
            zelf: &Py<Self>,
            value: PySetterValue<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value
                .ok_or_else(|| vm.new_attribute_error("attribute 'options' cannot be deleted"))?;
            // Validate that the value is non-negative
            if value < 0 {
                return Err(vm.new_value_error("options must be non-negative"));
            }

            // Deprecated SSL/TLS protocol version options
            let opt_no = OP_NO_SSLv2
                | OP_NO_SSLv3
                | OP_NO_TLSv1
                | OP_NO_TLSv1_1
                | OP_NO_TLSv1_2
                | OP_NO_TLSv1_3;

            // Get current options and calculate newly set bits
            let old_opts = *zelf.options.read();
            let set = !old_opts & value; // Bits being newly set

            // Warn if any deprecated options are being newly set
            if (set & opt_no) != 0 {
                _warnings::warn(
                    vm.ctx.exceptions.deprecation_warning,
                    "ssl.OP_NO_SSL*/ssl.OP_NO_TLS* options are deprecated".to_owned(),
                    2, // stack_level = 2
                    vm,
                )?;
            }

            *zelf.options.write() = value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn minimum_version(zelf: &Py<Self>) -> i32 {
            let v = *zelf.minimum_version.read();
            // return MINIMUM_SUPPORTED if value is 0
            if v == 0 { PROTO_MINIMUM_SUPPORTED } else { v }
        }

        #[pygetset(setter)]
        fn set_minimum_version(
            zelf: &Py<Self>,
            value: PySetterValue<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'minimum_version' cannot be deleted")
            })?;
            // Validate that the value is a valid TLS version constant
            // Valid values: 0 (default), -2 (MINIMUM_SUPPORTED), -1 (MAXIMUM_SUPPORTED),
            // or 0x0300-0x0304 (SSLv3-TLSv1.3)
            if value != 0
                && value != -2
                && value != -1
                && !(PROTO_SSLv3..=PROTO_TLSv1_3).contains(&value)
            {
                return Err(vm.new_value_error(format!("invalid protocol version: {value}")));
            }
            Self::warn_deprecated_tls_version(value, vm)?;

            // Convert special values to rustls actual supported versions
            // MINIMUM_SUPPORTED (-2) -> 0 (auto-negotiate)
            // MAXIMUM_SUPPORTED (-1) -> MAXIMUM_VERSION (TLSv1.3)
            let normalized_value = match value {
                PROTO_MINIMUM_SUPPORTED => 0,               // Auto-negotiate
                PROTO_MAXIMUM_SUPPORTED => MAXIMUM_VERSION, // TLSv1.3
                _ => value,
            };
            *zelf.minimum_version.write() = normalized_value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pygetset]
        fn maximum_version(zelf: &Py<Self>) -> i32 {
            let v = *zelf.maximum_version.read();
            // return MAXIMUM_SUPPORTED if value is 0
            if v == 0 { PROTO_MAXIMUM_SUPPORTED } else { v }
        }

        #[pygetset(setter)]
        fn set_maximum_version(
            zelf: &Py<Self>,
            value: PySetterValue<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'maximum_version' cannot be deleted")
            })?;
            // Validate that the value is a valid TLS version constant
            // Valid values: 0 (default), -2 (MINIMUM_SUPPORTED), -1 (MAXIMUM_SUPPORTED),
            // or 0x0300-0x0304 (SSLv3-TLSv1.3)
            if value != 0
                && value != -2
                && value != -1
                && !(PROTO_SSLv3..=PROTO_TLSv1_3).contains(&value)
            {
                return Err(vm.new_value_error(format!("invalid protocol version: {value}")));
            }
            Self::warn_deprecated_tls_version(value, vm)?;

            // Convert special values to rustls actual supported versions
            // MAXIMUM_SUPPORTED (-1) -> 0 (auto-negotiate)
            // MINIMUM_SUPPORTED (-2) -> MINIMUM_VERSION (TLSv1.2)
            let normalized_value = match value {
                PROTO_MAXIMUM_SUPPORTED => 0,               // Auto-negotiate
                PROTO_MINIMUM_SUPPORTED => MINIMUM_VERSION, // TLSv1.2
                _ => value,
            };
            *zelf.maximum_version.write() = normalized_value;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn load_cert_chain(
            zelf: &Py<Self>,
            args: LoadCertChainArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let crypto_ext = CryptoExt::get_ext();

            // Parse certfile argument (str or bytes) to path
            let cert_path = Self::parse_path_arg(&args.certfile, vm)?;

            // Parse keyfile argument (default to certfile if not provided)
            let key_path = match args.keyfile {
                Some(ref k) => Self::parse_path_arg(k, vm)?,
                None => cert_path.clone(),
            };

            // Parse password argument (str, bytes-like, or callable)
            // Callable passwords are NOT invoked immediately (lazy evaluation)
            let (password_str, password_callable) =
                Self::parse_password_argument(args.password.as_ref(), vm)?;

            // Validate immediate password length (limit: PEM_BUFSIZE = 1024 bytes)
            if let Some(ref pwd) = password_str
                && pwd.len() > PEM_BUFSIZE
            {
                return Err(vm.new_value_error(format!(
                    "password cannot be longer than {PEM_BUFSIZE} bytes",
                )));
            }

            // First attempt: Load with immediate password (or None if callable)
            let mut result =
                cert::load_cert_chain_from_file(&cert_path, &key_path, password_str.as_deref());

            // If failed and callable exists, invoke it and retry
            // This implements lazy evaluation: callable only invoked if password is actually needed
            if result
                .as_ref()
                .is_err_and(|error| !error.is::<rustpython_host_env::ssl::verify::CertFileError>())
                && let Some(callable) = password_callable
            {
                // Invoke callable - exceptions propagate naturally
                let pwd_result = callable.call((), vm)?;

                // Convert callable result to string
                let password_from_callable =
                    if let Ok(pwd_str) = PyUtf8StrRef::try_from_object(vm, pwd_result.clone()) {
                        pwd_str.as_str().to_owned()
                    } else if pwd_result.check_buffer() {
                        let pwd_bytes_like = ArgBytesLike::try_from_object(vm, pwd_result)?;
                        String::from_utf8(pwd_bytes_like.borrow_buf().to_vec()).map_err(|_| {
                            vm.new_type_error("password callback returned invalid UTF-8 bytes")
                        })?
                    } else {
                        return Err(
                            vm.new_type_error("password callback must return a string or bytes")
                        );
                    };

                // Validate callable password length
                if password_from_callable.len() > PEM_BUFSIZE {
                    return Err(vm.new_value_error(format!(
                        "password cannot be longer than {PEM_BUFSIZE} bytes",
                    )));
                }

                // Retry with callable password
                result = cert::load_cert_chain_from_file(
                    &cert_path,
                    &key_path,
                    Some(&password_from_callable),
                );
            }

            // Process result
            let (certs, key) = result.map_err(|e| {
                let e = match e.downcast::<rustpython_host_env::ssl::verify::CertFileError>() {
                    Ok(error) => {
                        let filename = if error.key_file {
                            args.keyfile.as_ref().unwrap_or(&args.certfile)
                        } else {
                            &args.certfile
                        };
                        let filename: PyObjectRef = match filename {
                            Either::A(s) => s.clone().into(),
                            Either::B(b) => vm.ctx.new_bytes(b.borrow_buf().to_vec()).into(),
                        };
                        let exc = error.error.into_pyexception(vm);
                        exc.as_object()
                            .set_attr("filename", filename, vm)
                            .expect("OSError.filename is writable");
                        return exc;
                    }
                    Err(error) => error,
                };
                // Try to downcast to io::Error to preserve errno information
                if let Ok(io_err) = e.downcast::<std::io::Error>() {
                    match io_err.kind() {
                        // File access errors (NotFound, PermissionDenied) - preserve errno
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                            io_err.into_pyexception(vm)
                        }
                        // Other io::Error types
                        std::io::ErrorKind::Other => {
                            let msg = io_err.to_string();
                            if msg.contains("Failed to decrypt") || msg.contains("wrong password") {
                                // Wrong password error
                                vm.new_os_subtype_error(
                                    PySSLError::class(&vm.ctx).to_owned(),
                                    None,
                                    msg,
                                )
                                .upcast()
                            } else {
                                // [SSL] PEM lib
                                super::compat::SslError::create_ssl_error_with_reason(
                                    vm,
                                    Some("SSL"),
                                    "",
                                    "PEM lib",
                                )
                            }
                        }
                        // PEM parsing errors - [SSL] PEM lib
                        _ => super::compat::SslError::create_ssl_error_with_reason(
                            vm,
                            Some("SSL"),
                            "",
                            "PEM lib",
                        ),
                    }
                } else {
                    // Unknown error type - [SSL] PEM lib
                    super::compat::SslError::create_ssl_error_with_reason(
                        vm,
                        Some("SSL"),
                        "",
                        "PEM lib",
                    )
                }
            })?;

            // Validate certificate and key match
            cert::validate_cert_key_match(&certs, &key).map_err(|e| {
                let msg = if e.contains("key values mismatch") {
                    "[SSL: KEY_VALUES_MISMATCH] key values mismatch".to_owned()
                } else {
                    e
                };
                vm.new_os_subtype_error(PySSLError::class(&vm.ctx).to_owned(), Some(0), msg)
                    .upcast()
            })?;

            // Auto-build certificate chain: if only leaf cert is in file, try to add CA certs
            // This matches OpenSSL behavior where it automatically includes intermediate/CA certs
            let mut full_chain = certs.clone();
            if full_chain.len() == 1 {
                // Only have leaf cert, try to build chain from CA certs
                let ca_certs_der = zelf.ca_certs_der.read();
                if !ca_certs_der.is_empty() {
                    // Use build_verified_chain to construct full chain
                    let chain_result = cert::build_verified_chain(&full_chain, &ca_certs_der);
                    if chain_result.len() > 1 {
                        // Successfully built a longer chain
                        full_chain = chain_result.into_iter().map(CertificateDer::from).collect();
                    }
                }
            }

            // Additional validation: Create CertifiedKey to ensure rustls accepts it
            let signing_key = crypto_ext.any_supported_key(&key).map_err(|_| {
                vm.new_os_subtype_error(
                    PySSLError::class(&vm.ctx).to_owned(),
                    None,
                    "[SSL: KEY_VALUES_MISMATCH] key values mismatch",
                )
                .upcast()
            })?;

            let certified_key = CertifiedKey::new(full_chain.clone(), signing_key);
            if certified_key.keys_match().is_err() {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "[SSL: KEY_VALUES_MISMATCH] key values mismatch",
                    )
                    .upcast());
            }

            // Add cert/key pair to collection (OpenSSL allows multiple cert/key pairs)
            // Store both CertifiedKey (for server) and PrivateKeyDer (for client mTLS)
            let cert_der = &full_chain[0];
            let mut cert_keys = zelf.cert_keys.write();

            // Remove any existing cert/key pair with the same certificate
            // (This allows updating cert/key pair without duplicating)
            cert_keys.retain(|(existing, _)| &existing.cert[0] != cert_der);

            // Add new cert/key pair as tuple
            cert_keys.push((Arc::new(certified_key), key));
            zelf.invalidate_policy();

            Ok(())
        }

        #[pymethod]
        fn load_verify_locations(
            zelf: &Py<Self>,
            args: LoadVerifyLocationsArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // Check that at least one argument is provided
            let has_cafile = args.cafile.is_some();
            let has_capath = args.capath.is_some();
            let has_cadata = args.cadata.is_some();

            if !has_cafile && !has_capath && !has_cadata {
                return Err(vm.new_type_error("cafile, capath and cadata cannot be all omitted"));
            }

            // Parse arguments BEFORE acquiring locks to reduce lock scope
            let cafile_path = if let Some(ref cafile_obj) = args.cafile {
                Some(Self::parse_path_arg(cafile_obj, vm)?)
            } else {
                None
            };

            let capath_dir = if let Some(ref capath_obj) = args.capath {
                Some(Self::parse_path_arg(capath_obj, vm)?)
            } else {
                None
            };

            let cadata_parsed = if let Some(ref cadata_obj) = args.cadata {
                let is_string = matches!(cadata_obj, Either::A(_));
                let data_vec = zelf.parse_cadata_arg(cadata_obj, vm)?;
                Some((data_vec, is_string))
            } else {
                None
            };

            // Check for CRL before acquiring main locks
            let (crl_opt, cafile_is_crl) = if let Some(ref path) = cafile_path {
                let crl = zelf.load_crl_from_file(path, vm)?;
                let is_crl = crl.is_some();
                (crl, is_crl)
            } else {
                (None, false)
            };

            // Loaders may partially update trust before returning an error.
            let _policy_change = ContextPolicyChange(zelf);
            // If it's a CRL, just add it (separate lock, no conflict with root_store)
            if let Some(crl) = crl_opt {
                zelf.crls.write().push(crl);
            }

            // Now acquire write locks for certificate loading
            let mut root_store = zelf.root_certs.write();
            let mut ca_certs_der = zelf.ca_certs_der.write();

            // Load from file (if not CRL)
            if let Some(ref path) = cafile_path
                && !cafile_is_crl
            {
                // Not a CRL, load as certificate
                let stats =
                    zelf.load_certs_from_file_helper(&mut root_store, &mut ca_certs_der, path, vm)?;
                zelf.update_cert_stats(stats);
            }

            // Load from bytes or str
            if let Some((ref data_vec, is_string)) = cadata_parsed {
                let stats = zelf.load_certs_from_bytes_helper(
                    &mut root_store,
                    &mut ca_certs_der,
                    data_vec,
                    is_string, // PEM only for strings
                    vm,
                )?;
                zelf.update_cert_stats(stats);
            }

            drop(root_store);
            drop(ca_certs_der);
            if let Some(dir_path) = capath_dir {
                zelf.add_verify_dir(dir_path);
            }
            zelf.invalidate_policy();

            Ok(())
        }

        /// Helper: Get path from Python's os.environ
        fn get_env_path(
            environ: &PyObject,
            var_name: &str,
            vm: &VirtualMachine,
        ) -> PyResult<String> {
            let path_obj = environ.get_item(var_name, vm)?;
            path_obj.try_into_value(vm)
        }

        /// Helper: Try to load certificates from Python's os.environ variables
        ///
        /// Returns true if certificates were successfully loaded from
        /// `SSL_CERT_FILE`. `SSL_CERT_DIR` is an independent source and its
        /// certificates remain hidden from store statistics until used.
        ///
        /// We use Python's os.environ instead of Rust's std::env
        /// because Python code can modify os.environ at runtime (e.g.,
        /// `os.environ['SSL_CERT_FILE'] = '/path'`), but the native certificate
        /// loader uses std::env which only sees the process environment.
        fn try_load_from_python_environ(
            &self,
            store: &mut rustls::RootCertStore,
            vm: &VirtualMachine,
        ) -> PyResult<bool> {
            let os_module = vm.import("os", 0)?;
            let environ = os_module.get_attr("environ", vm)?;

            let mut loaded_certs = Vec::new();
            let mut loaded_file = false;

            if let Ok(cert_file) = Self::get_env_path(&environ, "SSL_CERT_FILE", vm)
                && rustpython_host_env::fs::exists(&cert_file)
            {
                let mut loader = cert::CertLoader::new(store, &mut loaded_certs);
                if let Ok(stats) = loader.load_from_file(&cert_file) {
                    self.update_cert_stats(stats);
                    loaded_file = true;
                }
            }

            if let Ok(cert_dir) = Self::get_env_path(&environ, "SSL_CERT_DIR", vm)
                && rustpython_host_env::fs::is_dir(&cert_dir)
            {
                self.add_verify_dir(cert_dir);
            }

            Ok(loaded_file)
        }

        /// Helper: Load system certificates using rustls-native-certs
        ///
        /// This uses platform-specific methods:
        /// - Linux: host CA file/directory paths
        /// - macOS: Keychain API
        /// - Windows: System certificate store (ROOT + CA stores)
        fn load_system_certificates(
            &self,
            store: &mut rustls::RootCertStore,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            #[cfg(windows)]
            {
                let store_names = ["ROOT", "CA"];

                for store_name in store_names {
                    let certs = rustpython_host_env::cert_store::enum_certificates(store_name);
                    for cert_ctx in certs.entries {
                        let cert = rustls::pki_types::CertificateDer::from(cert_ctx.der.to_vec());
                        let is_ca = cert::is_ca_certificate(cert.as_ref());
                        if store.add(cert).is_ok() {
                            *self.x509_cert_count.write() += 1;
                            if is_ca {
                                *self.ca_cert_count.write() += 1;
                            }
                        }
                    }
                }

                if *self.x509_cert_count.read() == 0 {
                    return Err(vm.new_os_error("Failed to load certificates from Windows store"));
                }

                Ok(())
            }

            #[cfg(not(windows))]
            {
                let result = rustpython_host_env::native_certs::load();

                // Load successfully found certificates
                for cert in result.certs {
                    let is_ca = cert::is_ca_certificate(&cert);
                    if store.add(cert.into()).is_ok() {
                        *self.x509_cert_count.write() += 1;
                        if is_ca {
                            *self.ca_cert_count.write() += 1;
                        }
                    }
                }

                // If there were errors but some certs loaded, just continue
                // If NO certs loaded and there were errors, report the first error
                if *self.x509_cert_count.read() == 0 && !result.errors.is_empty() {
                    return Err(vm.new_os_error(format!(
                        "Failed to load native certificates: {}",
                        result.errors[0]
                    )));
                }

                Ok(())
            }
        }

        #[pymethod]
        fn load_default_certs(
            zelf: &Py<Self>,
            _purpose: OptionalArg<i32>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let _policy_change = ContextPolicyChange(zelf);
            let mut store = zelf.root_certs.write();

            #[cfg(windows)]
            {
                // Windows: Load system certificates first, then additionally load from env
                // see: test_load_default_certs_env_windows
                let _ = zelf.load_system_certificates(&mut store, vm);

                let _ = zelf.try_load_from_python_environ(&mut store, vm)?;
            }

            #[cfg(not(windows))]
            {
                // Non-Windows: Try env vars first; only fallback to system certs if not set
                // see: test_load_default_certs_env
                let loaded = zelf.try_load_from_python_environ(&mut store, vm)?;

                if !loaded {
                    let _ = zelf.load_system_certificates(&mut store, vm);
                }
            }

            // If no certificates were loaded from system, fallback to webpki-roots (Mozilla CA bundle)
            // This ensures we always have some trusted root certificates even if system cert loading fails
            if *zelf.x509_cert_count.read() == 0 {
                use webpki_roots;

                // webpki_roots provides TLS_SERVER_ROOTS as &[TrustAnchor]
                // We can use extend() to add them to the RootCertStore
                let webpki_count = webpki_roots::TLS_SERVER_ROOTS.len();
                store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

                *zelf.x509_cert_count.write() += webpki_count;
                *zelf.ca_cert_count.write() += webpki_count;
            }

            drop(store);
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn set_alpn_protocols(
            zelf: &Py<Self>,
            protocols: PyListRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let mut alpn_list = Vec::new();
            for item in protocols.borrow_vec().iter() {
                let bytes = ArgBytesLike::try_from_object(vm, item.clone())?;
                alpn_list.push(bytes.borrow_buf().to_vec());
            }
            *zelf.alpn_protocols.write() = alpn_list;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn _set_alpn_protocols(
            zelf: &Py<Self>,
            protos: ArgBytesLike,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let bytes = protos.borrow_buf();
            let alpn_list = parse_length_prefixed_alpn(&bytes, vm)?;
            *zelf.alpn_protocols.write() = alpn_list;
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn set_ciphers(
            zelf: &Py<Self>,
            cipherlist: PyUtf8StrRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // `SSL_CTX_set_cipher_list` reports one failure for a string it
            // cannot read and for a readable one that selects nothing, and the
            // TLS 1.3 suites are not among what it can select -- they have
            // their own setter -- so a string naming only those selects
            // nothing either.
            let (mut selected_ciphers, suite_b_kx_groups) =
                cipher::CipherList::parse_to_rustls(cipherlist.as_str())
                    .ok()
                    .filter(|(suites, _)| suites.iter().any(|s| s.tls13().is_none()))
                    .ok_or_else(|| {
                        vm.new_os_subtype_error(
                            PySSLError::class(&vm.ctx).to_owned(),
                            None,
                            "No cipher can be selected.".to_owned(),
                        )
                        .upcast()
                    })?;

            // TLS 1.3 has a separate setter. Preserve its current selection.
            let current = zelf.selected_ciphers.read();
            selected_ciphers = cipher::restore_default_tls13(
                selected_ciphers,
                current
                    .as_deref()
                    .unwrap_or_else(|| CryptoExt::get_ext().default_ciphers_or_provider()),
            );
            drop(current);

            *zelf.selected_ciphers.write() = Some(selected_ciphers);
            *zelf.suite_b_kx_groups.write() = suite_b_kx_groups;
            zelf.invalidate_policy();

            Ok(())
        }

        #[pymethod]
        fn set_ciphersuites(
            zelf: &Py<Self>,
            ciphersuites: PyUtf8StrRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let list = ciphersuites.as_str();
            if list.contains('\0') {
                return Err(vm.new_value_error("embedded null character"));
            }
            let mut selected = Vec::new();
            for name in list.split(':') {
                if let Some(suite) = CryptoExt::get_ext()
                    .all_ciphers_or_default()
                    .iter()
                    .find(|suite| suite.tls13().is_some() && cipher::describe(suite).name == name)
                    && !selected.contains(suite)
                {
                    selected.push(*suite);
                }
            }
            if selected.is_empty() && !list.is_empty() {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "No cipher suite can be selected.".to_owned(),
                    )
                    .upcast());
            }
            let mut current = zelf.selected_ciphers.write();
            selected.extend(
                current
                    .as_deref()
                    .unwrap_or_else(|| CryptoExt::get_ext().default_ciphers_or_provider())
                    .iter()
                    .filter(|suite| suite.tls13().is_none())
                    .copied(),
            );
            *current = Some(selected);
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn set_groups(
            zelf: &Py<Self>,
            grouplist: PyUtf8StrRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let list = grouplist.as_str();
            if list.contains('\0') {
                return Err(vm.new_value_error("embedded null character"));
            }
            let mut groups: Vec<&'static dyn SupportedKxGroup> = Vec::new();
            if !list.is_empty() {
                for name in list.split(':') {
                    let (name, optional) =
                        name.strip_prefix('?').map_or((name, false), |n| (n, true));
                    match cipher::kx_group_by_openssl_name(name) {
                        Some(group) if !groups.iter().any(|g| g.name() == group.name()) => {
                            groups.push(group)
                        }
                        Some(_) => {}
                        None if optional => {}
                        None => {
                            return Err(vm
                                .new_os_subtype_error(
                                    PySSLError::class(&vm.ctx).to_owned(),
                                    None,
                                    "unrecognized group".to_owned(),
                                )
                                .upcast());
                        }
                    }
                }
            }
            *zelf.kx_groups.write() = Some(groups);
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn set_server_sigalgs(
            zelf: &Py<Self>,
            sigalgslist: PyUtf8StrRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let list = sigalgslist.as_str();
            if list.contains('\0') {
                return Err(vm.new_value_error("embedded null character"));
            }
            let schemes = rustpython_host_env::ssl::sigalg::parse_list(list).map_err(|error| {
                vm.new_os_subtype_error(
                    PySSLError::class(&vm.ctx).to_owned(),
                    None,
                    error.to_owned(),
                )
                .upcast()
            })?;
            *zelf.server_sigalgs.write() = Some(schemes);
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn get_ciphers(zelf: &Py<Self>, vm: &VirtualMachine) -> PyListRef {
            // What the last `set_ciphers` selected, or the provider defaults
            // when no cipher string was given.
            let selected = zelf.selected_ciphers.read().clone();
            let suites = selected
                .unwrap_or_else(|| CryptoExt::get_ext().default_ciphers_or_provider().to_vec());

            let cipher_list = suites
                .iter()
                .map(|suite| {
                    let cipher = cipher::describe(suite);
                    let dict = vm.ctx.new_dict();
                    let items: [(&str, PyObjectRef); 6] = [
                        ("id", vm.ctx.new_int(cipher.id).into()),
                        ("name", vm.ctx.new_str(cipher.name).into()),
                        ("protocol", vm.ctx.new_str(cipher.protocol).into()),
                        ("strength_bits", vm.ctx.new_int(cipher.bits).into()),
                        ("alg_bits", vm.ctx.new_int(cipher.bits).into()),
                        ("description", vm.ctx.new_str(cipher.description).into()),
                    ];
                    for (key, value) in items {
                        dict.set_item(key, value, vm).unwrap();
                    }
                    dict.into()
                })
                .collect::<Vec<_>>();

            PyListRef::from(vm.ctx.new_list(cipher_list))
        }

        #[pymethod]
        fn set_default_verify_paths(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()> {
            // Just call load_default_certs
            Self::load_default_certs(zelf, OptionalArg::Missing, vm)
        }

        #[pymethod]
        fn cert_store_stats(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            // Use the certificate counters that are updated in load_verify_locations
            let x509_count = *zelf.x509_cert_count.read() as i32;
            let ca_count = *zelf.ca_cert_count.read() as i32;

            let dict = vm.ctx.new_dict();
            dict.set_item("x509", vm.ctx.new_int(x509_count).into(), vm)?;
            dict.set_item("crl", vm.ctx.new_int(0).into(), vm)?; // CRL not supported
            dict.set_item("x509_ca", vm.ctx.new_int(ca_count).into(), vm)?;
            Ok(dict.into())
        }

        #[pymethod]
        fn session_stats(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            // Return session statistics
            // NOTE: This is a partial implementation - rustls doesn't expose all OpenSSL stats
            let dict = vm.ctx.new_dict();

            // Number of sessions currently in the cache
            let session_count = zelf.client_session_cache.read().len() as i32;
            dict.set_item("number", vm.ctx.new_int(session_count).into(), vm)?;

            // Client-side statistics (not tracked separately in this implementation)
            dict.set_item("connect", vm.ctx.new_int(0).into(), vm)?;
            dict.set_item("connect_good", vm.ctx.new_int(0).into(), vm)?;
            dict.set_item("connect_renegotiate", vm.ctx.new_int(0).into(), vm)?; // rustls doesn't support renegotiation

            // Server-side statistics
            let accept_count = zelf.accept_count.load(Ordering::SeqCst) as i32;
            dict.set_item("accept", vm.ctx.new_int(accept_count).into(), vm)?;
            dict.set_item("accept_good", vm.ctx.new_int(accept_count).into(), vm)?; // Assume all accepts are good
            dict.set_item("accept_renegotiate", vm.ctx.new_int(0).into(), vm)?; // rustls doesn't support renegotiation

            // Session reuse statistics
            let hits = zelf.session_hits.load(Ordering::SeqCst) as i32;
            dict.set_item("hits", vm.ctx.new_int(hits).into(), vm)?;

            // Misses, timeouts, and cache_full are not tracked in this implementation
            dict.set_item("misses", vm.ctx.new_int(0).into(), vm)?;
            dict.set_item("timeouts", vm.ctx.new_int(0).into(), vm)?;
            dict.set_item("cache_full", vm.ctx.new_int(0).into(), vm)?;

            Ok(dict.into())
        }

        #[pygetset]
        fn sni_callback(zelf: &Py<Self>) -> Option<PyObjectRef> {
            zelf.sni_callback.read().clone()
        }

        #[pygetset(setter)]
        fn set_sni_callback(
            zelf: &Py<Self>,
            callback: PySetterValue<Option<PyObjectRef>>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let callback = callback.ok_or_else(|| {
                vm.new_attribute_error("attribute 'sni_callback' cannot be deleted")
            })?;
            // Validate callback is callable or None
            if let Some(ref cb) = callback
                && !cb.is(vm.ctx.types.none_type)
                && !cb.is_callable()
            {
                return Err(vm.new_type_error("sni_callback must be callable or None"));
            }
            *zelf.sni_callback.write() = callback;
            Ok(())
        }

        #[pymethod]
        fn set_servername_callback(
            zelf: &Py<Self>,
            callback: Option<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // Alias for set_sni_callback
            Self::set_sni_callback(zelf, PySetterValue::Assign(callback), vm)
        }

        #[pygetset]
        fn security_level(_zelf: &Py<Self>) -> i32 {
            // rustls uses a fixed security level
            // Return 2 which is a reasonable default (equivalent to OpenSSL 1.1.0+ level 2)
            2
        }

        #[pygetset]
        fn _msg_callback(zelf: &Py<Self>) -> Option<PyObjectRef> {
            zelf.msg_callback.read().clone()
        }

        #[pygetset]
        fn keylog_filename(zelf: &Py<Self>) -> Option<PyObjectRef> {
            zelf.keylog_filename.read().clone()
        }

        #[pygetset(setter)]
        fn set_keylog_filename(
            zelf: &Py<Self>,
            value: PySetterValue,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let PySetterValue::Assign(value) = value else {
                return Err(vm.new_attribute_error("attribute 'keylog_filename' cannot be deleted"));
            };
            // CPython disables the old destination even if path conversion or
            // opening the replacement fails. Retain the original Python object
            // (including PathLike and str subclasses) for the getter and GC.
            let old_filename = zelf.keylog_filename.write().take();
            zelf.key_log
                .0
                .set_path(None, super::keylog::HEADER)
                .map_err(|e| e.into_pyexception(vm))?;
            drop(old_filename);
            if vm.is_none(&value) {
                return Ok(());
            }
            let path = FsPath::try_from_object(vm, value.clone())?.to_path_buf(vm)?;
            zelf.key_log
                .0
                .set_path(Some(&path), super::keylog::HEADER)
                .map_err(|e| {
                    let exc = e.into_pyexception(vm);
                    let _ = exc.as_object().set_attr("filename", value.clone(), vm);
                    exc
                })?;
            let _old_filename = zelf.keylog_filename.write().replace(value);
            Ok(())
        }

        #[pygetset(setter)]
        fn set__msg_callback(
            zelf: &Py<Self>,
            callback: PySetterValue<Option<PyObjectRef>>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let callback = callback.ok_or_else(|| {
                vm.new_attribute_error("attribute '_msg_callback' cannot be deleted")
            })?;
            // Validate callback is callable or None
            if let Some(ref cb) = callback
                && !cb.is(vm.ctx.types.none_type)
                && !cb.is_callable()
            {
                return Err(vm.new_type_error("msg_callback must be callable or None"));
            }
            *zelf.msg_callback.write() = callback;
            Ok(())
        }

        #[pymethod]
        fn get_ca_certs(
            zelf: &Py<Self>,
            args: GetCaCertsArgs,
            vm: &VirtualMachine,
        ) -> PyResult<PyListRef> {
            let binary_form = args.binary_form.into_bool();
            let ca_certs_der = zelf.ca_certs_der.read();

            let mut certs = Vec::new();
            for cert_der in ca_certs_der.iter() {
                // Parse certificate to check if it's a CA and get info
                match x509_parser::parse_x509_certificate(cert_der) {
                    Ok((_, cert)) => {
                        // Check if this is a CA certificate (BasicConstraints: CA=TRUE)
                        let is_ca = if let Ok(Some(bc_ext)) = cert.basic_constraints() {
                            bc_ext.value.ca
                        } else {
                            false
                        };

                        // Only include CA certificates
                        if !is_ca {
                            continue;
                        }

                        if binary_form {
                            // Return DER-encoded certificate as bytes
                            certs.push(vm.ctx.new_bytes(cert_der.clone()).into());
                        } else {
                            // Return certificate as dict (use helper from _test_decode_cert)
                            let dict = zelf.cert_der_to_dict(vm, cert_der)?;
                            certs.push(dict);
                        }
                    }
                    Err(_) => {
                        // Skip invalid certificates
                        continue;
                    }
                }
            }

            Ok(PyListRef::from(vm.ctx.new_list(certs)))
        }

        #[pymethod]
        fn load_dh_params(
            _zelf: &Py<Self>,
            path: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // Py_fopen audits before filesystem conversion or opening.
            vm.audit("open", || (path.clone(), "rb", 0))?;
            // Validate filepath is not None
            if vm.is_none(&path) {
                return Err(vm.new_type_error("DH params filepath cannot be None"));
            }

            // Validate filepath is str or bytes
            let path_str = if let Ok(s) = PyUtf8StrRef::try_from_object(vm, path.clone()) {
                s.as_str().to_owned()
            } else if path.check_buffer() {
                let b = ArgBytesLike::try_from_object(vm, path)?;
                String::from_utf8(b.borrow_buf().to_vec())
                    .map_err(|_| vm.new_value_error("Invalid path encoding"))?
            } else {
                return Err(vm.new_type_error("DH params filepath must be str or bytes"));
            };

            // Check if file exists
            if !rustpython_host_env::fs::exists(&path_str) {
                // Create FileNotFoundError with errno=ENOENT (2)
                let exc = vm.new_os_subtype_error(
                    vm.ctx.exceptions.file_not_found_error.to_owned(),
                    Some(2), // errno = ENOENT (2)
                    "No such file or directory",
                );
                // Set filename attribute
                let _ = exc
                    .as_object()
                    .set_attr("filename", vm.ctx.new_str(path_str), vm);
                return Err(exc.upcast());
            }

            // Validate that the file contains DH parameters
            // Read the file and check for DH PARAMETERS header
            let contents = rustpython_host_env::fs::read_to_string(&path_str)
                .map_err(|e| vm.new_os_error(e.to_string()))?;

            if !contents.contains("BEGIN DH PARAMETERS")
                && !contents.contains("BEGIN X9.42 DH PARAMETERS")
            {
                // File exists but doesn't contain DH parameters - raise SSLError
                // [PEM: NO_START_LINE] no start line
                return Err(super::compat::SslError::create_ssl_error_with_reason(
                    vm,
                    Some("PEM"),
                    "NO_START_LINE",
                    "[PEM: NO_START_LINE] no start line",
                ));
            }

            // rustls doesn't use DH parameters (it uses ECDHE for key exchange)
            // This is a no-op for compatibility with OpenSSL-based code
            Ok(())
        }

        #[pymethod]
        fn set_ecdh_curve(zelf: &Py<Self>, name: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            // Validate name is not None
            if vm.is_none(&name) {
                return Err(vm.new_type_error("ECDH curve name cannot be None"));
            }

            // Validate name is str or bytes
            let curve_name = if let Ok(s) = PyUtf8StrRef::try_from_object(vm, name.clone()) {
                s.as_str().to_owned()
            } else if name.check_buffer() {
                let b = ArgBytesLike::try_from_object(vm, name)?;
                String::from_utf8(b.borrow_buf().to_vec())
                    .map_err(|_| vm.new_value_error("Invalid curve name encoding"))?
            } else {
                return Err(vm.new_type_error("ECDH curve name must be str or bytes"));
            };

            let groups =
                curve_name_to_kx_group(&curve_name).map_err(|error| vm.new_value_error(error))?;
            *zelf.kx_groups.write() = Some(groups);
            zelf.invalidate_policy();
            Ok(())
        }

        #[pymethod]
        fn _wrap_socket(
            zelf: PyRef<Self>,
            args: WrapSocketArgs,
            vm: &VirtualMachine,
        ) -> PyResult<PyRef<PySSLSocket>> {
            let server_side = args.server_side.into_bool();
            let socket_mod = vm.import("socket", 0)?;
            let socket_class = socket_mod.get_attr("socket", vm)?;

            // Convert server_hostname to Option<String>
            // Handle both missing argument and None value
            let hostname = match args.server_hostname {
                Some(hostname_str) => {
                    let hostname = hostname_str.as_str();
                    validate_hostname(hostname, vm)?;
                    Some(hostname.to_string())
                }
                None => None,
            };

            // Validate socket type and context protocol
            if server_side && zelf.protocol == PROTOCOL_TLS_CLIENT {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "Cannot create a server socket with a PROTOCOL_TLS_CLIENT context",
                    )
                    .upcast());
            }
            if !server_side && zelf.protocol == PROTOCOL_TLS_SERVER {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "Cannot create a client socket with a PROTOCOL_TLS_SERVER context",
                    )
                    .upcast());
            }

            // Create _SSLSocket instance
            let ssl_socket = PySSLSocket {
                io: SocketOrBio::Socket {
                    sock: args.sock.clone(),
                    send: socket_class.get_attr("send", vm)?,
                    recv: socket_class.get_attr("recv", vm)?,
                },
                record_cursor: PyMutex::new(RecordCursor::default()),
                key_log: Arc::new(super::keylog::ConnectionKeyLog::new(zelf.key_log.clone())),
                context: PyRwLock::new(zelf),
                server_side,
                server_hostname: PyRwLock::new(hostname),
                connection: PyMutex::new(None),
                state: PyMutex::new(TlsState::new(server_side)),
                got_eof_error: AtomicBool::new(false),
                session_was_reused: PyMutex::new(false),
                owner: PyRwLock::new(args.owner.map(|o| o.downgrade(None, vm)).transpose()?),
                session: PyRwLock::new(None),
                client_config: PyRwLock::new(None),
                chain_builder: PyRwLock::new(None),
                verified_chain: PyRwLock::new(None),
                client_session_store: PyRwLock::new(None),
                pending_tls_output: PyMutex::new(Vec::new()),
                msg_state: PyMutex::new(super::msg::MsgState::default()),
                pending_msg_exc: PyMutex::new(None),
                deferred_cert_error: Arc::new(ParkingRwLock::new(None)),
            };

            // Create PyRef with correct type
            let ssl_socket_ref = ssl_socket
                .into_ref_with_type(vm, vm.class("_ssl", "_SSLSocket"))
                .map_err(|_| vm.new_type_error("Failed to create SSLSocket"))?;

            if let Some(session) = args.session
                && !vm.is_none(&session)
            {
                PySSLSocket::set_session(&ssl_socket_ref, PySetterValue::Assign(session), vm)?;
            }

            Ok(ssl_socket_ref)
        }

        #[pymethod]
        fn _wrap_bio(
            zelf: PyRef<Self>,
            args: WrapBioArgs,
            vm: &VirtualMachine,
        ) -> PyResult<PyRef<PySSLSocket>> {
            // Convert server_hostname to Option<String>
            // Handle both missing argument and None value
            let hostname = match args.server_hostname {
                Some(hostname_str) => {
                    let hostname = hostname_str.as_str();
                    validate_hostname(hostname, vm)?;
                    Some(hostname.to_string())
                }
                None => None,
            };

            let server_side = args.server_side.into_bool();

            // Validate socket type and context protocol
            if server_side && zelf.protocol == PROTOCOL_TLS_CLIENT {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "Cannot create a server socket with a PROTOCOL_TLS_CLIENT context",
                    )
                    .upcast());
            }
            if !server_side && zelf.protocol == PROTOCOL_TLS_SERVER {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "Cannot create a client socket with a PROTOCOL_TLS_SERVER context",
                    )
                    .upcast());
            }

            // Create _SSLSocket instance with BIO mode
            let ssl_socket = PySSLSocket {
                io: SocketOrBio::Bio {
                    incoming: args.incoming,
                    outgoing: args.outgoing,
                },

                record_cursor: PyMutex::new(RecordCursor::default()),
                key_log: Arc::new(super::keylog::ConnectionKeyLog::new(zelf.key_log.clone())),
                context: PyRwLock::new(zelf),
                server_side,
                server_hostname: PyRwLock::new(hostname),
                connection: PyMutex::new(None),
                state: PyMutex::new(TlsState::new(server_side)),
                got_eof_error: AtomicBool::new(false),
                session_was_reused: PyMutex::new(false),
                owner: PyRwLock::new(args.owner.map(|o| o.downgrade(None, vm)).transpose()?),
                session: PyRwLock::new(None),
                client_config: PyRwLock::new(None),
                chain_builder: PyRwLock::new(None),
                verified_chain: PyRwLock::new(None),
                client_session_store: PyRwLock::new(None),
                pending_tls_output: PyMutex::new(Vec::new()),
                msg_state: PyMutex::new(super::msg::MsgState::default()),
                pending_msg_exc: PyMutex::new(None),
                deferred_cert_error: Arc::new(ParkingRwLock::new(None)),
            };

            let ssl_socket_ref = ssl_socket
                .into_ref_with_type(vm, vm.class("_ssl", "_SSLSocket"))
                .map_err(|_| vm.new_type_error("Failed to create SSLSocket"))?;

            if let Some(session) = args.session
                && !vm.is_none(&session)
            {
                PySSLSocket::set_session(&ssl_socket_ref, PySetterValue::Assign(session), vm)?;
            }

            Ok(ssl_socket_ref)
        }

        // Helper functions (private):

        /// Parse path argument (str or bytes) to string
        fn parse_path_arg(
            arg: &Either<PyStrRef, ArgBytesLike>,
            vm: &VirtualMachine,
        ) -> PyResult<String> {
            match arg {
                Either::A(s) => Ok(s.clone().try_into_utf8(vm)?.as_str().to_owned()),
                Either::B(b) => String::from_utf8(b.borrow_buf().to_vec())
                    .map_err(|_| vm.new_value_error("path contains invalid UTF-8")),
            }
        }

        /// Parse password argument (str, bytes-like, or callable)
        ///
        /// Returns (immediate_password, callable) where:
        /// - immediate_password: Some(string) if password is str/bytes, None if callable
        /// - callable: Some(PyObjectRef) if password is callable, None otherwise
        fn parse_password_argument(
            password: Option<&PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<(Option<String>, Option<PyObjectRef>)> {
            match password {
                Some(p) => {
                    if vm.is_none(p) {
                        return Ok((None, None));
                    }

                    // Try string
                    if let Ok(pwd_str) = PyUtf8StrRef::try_from_object(vm, p.clone()) {
                        Ok((Some(pwd_str.as_str().to_owned()), None))
                    }
                    // Try bytes-like
                    else if p.check_buffer() {
                        let pwd_bytes_like = ArgBytesLike::try_from_object(vm, p.clone())?;
                        let pwd = String::from_utf8(pwd_bytes_like.borrow_buf().to_vec())
                            .map_err(|_| vm.new_type_error("password bytes must be valid UTF-8"))?;
                        Ok((Some(pwd), None))
                    }
                    // Try callable
                    else if p.is_callable() {
                        Ok((None, Some(p.clone())))
                    } else {
                        Err(vm.new_type_error("password should be a string or callable"))
                    }
                }
                _ => Ok((None, None)),
            }
        }

        /// Helper: Load certificates from file into existing store
        fn load_certs_from_file_helper(
            &self,
            root_store: &mut RootCertStore,
            ca_certs_der: &mut Vec<Vec<u8>>,
            path: &str,
            vm: &VirtualMachine,
        ) -> PyResult<cert::CertStats> {
            let mut loader = cert::CertLoader::new(root_store, ca_certs_der);
            loader.load_from_file(path).map_err(|e| {
                // Preserve errno for file access errors (NotFound, PermissionDenied)
                match e.kind() {
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                        e.into_pyexception(vm)
                    }
                    // PEM parsing errors
                    _ => super::compat::SslError::create_ssl_error_with_reason(
                        vm,
                        Some("X509"),
                        "",
                        "PEM lib",
                    ),
                }
            })
        }

        /// Helper: Load certificates from bytes into existing store
        fn load_certs_from_bytes_helper(
            &self,
            root_store: &mut RootCertStore,
            ca_certs_der: &mut Vec<Vec<u8>>,
            data: &[u8],
            pem_only: bool,
            vm: &VirtualMachine,
        ) -> PyResult<cert::CertStats> {
            let mut loader = cert::CertLoader::new(root_store, ca_certs_der);
            // treat_all_as_ca=true: CPython counts all certificates loaded via cadata as CA certs
            // regardless of their Basic Constraints extension
            // pem_only=true for string input
            loader
                .load_from_bytes_ex(data, true, pem_only)
                .map_err(|e| {
                    // Preserve specific error messages from cert.rs
                    let err_msg = e.to_string();
                    if err_msg.contains("no start line") {
                        vm.new_os_subtype_error(
                            PySSLError::class(&vm.ctx).to_owned(),
                            None,
                            "no start line: cadata does not contain a certificate",
                        )
                        .upcast()
                    } else if err_msg.contains("not enough data") {
                        vm.new_os_subtype_error(
                            PySSLError::class(&vm.ctx).to_owned(),
                            None,
                            "not enough data: cadata does not contain a certificate",
                        )
                        .upcast()
                    } else {
                        vm.new_os_subtype_error(
                            PySSLError::class(&vm.ctx).to_owned(),
                            None,
                            err_msg,
                        )
                        .upcast()
                    }
                })
        }

        /// Helper: Try to parse data as CRL (PEM or DER format)
        fn try_parse_crl(
            &self,
            data: &[u8],
        ) -> Result<CertificateRevocationListDer<'static>, String> {
            // Try PEM format first
            let mut cursor = std::io::Cursor::new(data);
            let mut crl_iter = rustls_pemfile::crls(&mut cursor);
            if let Some(Ok(crl)) = crl_iter.next() {
                return Ok(crl);
            }

            // Try DER format
            // Basic validation: CRL should start with SEQUENCE tag (0x30)
            if !data.is_empty() && data[0] == 0x30 {
                return Ok(CertificateRevocationListDer::from(data.to_vec()));
            }

            Err("Not a valid CRL file".to_string())
        }

        /// Helper: Load CRL from file
        fn load_crl_from_file(
            &self,
            path: &str,
            vm: &VirtualMachine,
        ) -> PyResult<Option<CertificateRevocationListDer<'static>>> {
            let data = rustpython_host_env::fs::read(path).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    e.into_pyexception(vm)
                }
                _ => vm.new_os_error(e.to_string()),
            })?;

            match self.try_parse_crl(&data) {
                Ok(crl) => Ok(Some(crl)),
                Err(_) => Ok(None), // Not a CRL file, might be a cert file
            }
        }

        /// Helper: Parse cadata argument (str or bytes)
        fn parse_cadata_arg(
            &self,
            arg: &Either<PyStrRef, ArgBytesLike>,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            match arg {
                Either::A(s) => Ok(s.clone().try_into_utf8(vm)?.as_str().as_bytes().to_vec()),
                Either::B(b) => Ok(b.borrow_buf().to_vec()),
            }
        }

        /// Helper: Update certificate statistics
        fn update_cert_stats(&self, stats: cert::CertStats) {
            *self.x509_cert_count.write() += stats.total_certs;
            *self.ca_cert_count.write() += stats.ca_certs;
        }
    }

    impl PySSLContext {
        #[inline]
        fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> String {
            format!("<SSLContext(protocol={})>", zelf.protocol)
        }
    }

    impl Constructor for PySSLContext {
        type Args = (i32,);

        fn py_new(
            _cls: &Py<PyType>,
            (protocol,): Self::Args,
            vm: &VirtualMachine,
        ) -> PyResult<Self> {
            let crypto_ext = CryptoExt::get_ext();

            let deprecated_protocol = match protocol {
                PROTOCOL_TLS => Some("PROTOCOL_TLS"),
                PROTOCOL_TLSv1_2 => Some("PROTOCOL_TLSv1_2"),
                PROTOCOL_TLS_CLIENT | PROTOCOL_TLS_SERVER | PROTOCOL_TLSv1_3 => None,
                PROTOCOL_TLSv1 | PROTOCOL_TLSv1_1 => {
                    return Err(vm.new_value_error(
                        "TLS 1.0 and 1.1 are not supported by rustls for security reasons",
                    ));
                }
                _ => {
                    return Err(vm.new_value_error(format!("invalid protocol version: {protocol}")));
                }
            };
            if let Some(protocol_name) = deprecated_protocol {
                _warnings::warn(
                    vm.ctx.exceptions.deprecation_warning,
                    format!("ssl.{protocol_name} is deprecated"),
                    2,
                    vm,
                )?;
            }

            // Set default options
            // OP_ALL | OP_NO_SSLv2 | OP_NO_SSLv3 | OP_NO_COMPRESSION |
            // OP_CIPHER_SERVER_PREFERENCE | OP_SINGLE_DH_USE | OP_SINGLE_ECDH_USE |
            // OP_ENABLE_MIDDLEBOX_COMPAT
            let default_options = OP_ALL
                | OP_NO_SSLv2
                | OP_NO_SSLv3
                | OP_NO_COMPRESSION
                | OP_CIPHER_SERVER_PREFERENCE
                | OP_SINGLE_DH_USE
                | OP_SINGLE_ECDH_USE
                | OP_ENABLE_MIDDLEBOX_COMPAT;

            // Set default verify_mode based on protocol
            // PROTOCOL_TLS_CLIENT defaults to CERT_REQUIRED
            // PROTOCOL_TLS_SERVER defaults to CERT_NONE
            let default_verify_mode = if protocol == PROTOCOL_TLS_CLIENT {
                CERT_REQUIRED
            } else {
                CERT_NONE
            };

            // Set default verify_flags based on protocol
            // Both PROTOCOL_TLS_CLIENT and PROTOCOL_TLS_SERVER only set VERIFY_X509_TRUSTED_FIRST
            // Note: VERIFY_X509_PARTIAL_CHAIN and VERIFY_X509_STRICT are NOT set here
            // - they're only added by create_default_context() in Python's ssl.py
            let default_verify_flags = VERIFY_DEFAULT | VERIFY_X509_TRUSTED_FIRST;

            // Set minimum and maximum protocol versions based on protocol constant
            // specific protocol versions fix both min and max
            let (min_version, max_version) = match protocol {
                PROTOCOL_TLSv1_2 => (PROTO_TLSv1_2, PROTO_TLSv1_2), // Only TLS 1.2
                PROTOCOL_TLSv1_3 => (PROTO_TLSv1_3, PROTO_TLSv1_3), // Only TLS 1.3
                _ => (PROTO_MINIMUM_SUPPORTED, PROTO_MAXIMUM_SUPPORTED), // Auto-negotiate
            };

            // Session metadata is scoped to the SSLContext. Each per-connection
            // rustls session store records into this shared cache.
            let shared_session_cache = Arc::new(ParkingRwLock::new(HashMap::new()));
            Ok(Self {
                context_identity: Arc::new(()),
                policy_identity: PyRwLock::new(Arc::new(())),
                protocol,
                check_hostname: PyRwLock::new(protocol == PROTOCOL_TLS_CLIENT),
                host_flags: PyRwLock::new(0),
                verify_mode: PyRwLock::new(default_verify_mode),
                verify_flags: PyRwLock::new(default_verify_flags),
                server_config: PyRwLock::new(None),
                root_certs: PyRwLock::new(RootCertStore::empty()),
                ca_certs_der: PyRwLock::new(Vec::new()),
                capath_state: PyRwLock::new(CapathState::default()),
                crls: PyRwLock::new(Vec::new()),
                cert_keys: PyRwLock::new(Vec::new()),
                options: PyRwLock::new(default_options),
                alpn_protocols: PyRwLock::new(Vec::new()),
                post_handshake_auth: PyRwLock::new(false),
                num_tickets: PyRwLock::new(2), // TLS 1.3 default
                minimum_version: PyRwLock::new(min_version),
                maximum_version: PyRwLock::new(max_version),
                sni_callback: PyRwLock::new(None),
                msg_callback: PyRwLock::new(None),
                keylog_filename: PyRwLock::new(None),
                key_log: Arc::new(super::keylog::KeyLog::default()),
                kx_groups: PyRwLock::new(None),
                server_sigalgs: PyRwLock::new(None),
                ca_cert_count: PyRwLock::new(0),
                x509_cert_count: PyRwLock::new(0),
                // Use the shared cache created above
                client_session_cache: shared_session_cache,
                rustls_server_session_store: rustls::server::ServerSessionMemoryCache::new(
                    SSL_SESSION_CACHE_SIZE,
                ),
                server_ticketer: (crypto_ext.ticketer)()
                    .expect("Failed to create shared ticketer for TLS 1.2 session resumption"),
                accept_count: AtomicUsize::new(0),
                session_hits: AtomicUsize::new(0),
                selected_ciphers: PyRwLock::new(None),
                suite_b_kx_groups: PyRwLock::new(None),
            })
        }
    }

    #[derive(Debug)]
    enum SocketOrBio {
        Socket {
            sock: PyObjectRef,
            send: PyObjectRef,
            recv: PyObjectRef,
        },
        Bio {
            incoming: PyRef<PyMemoryBIO>,
            outgoing: PyRef<PyMemoryBIO>,
        },
    }

    unsafe impl crate::vm::object::Traverse for SocketOrBio {
        fn traverse(&self, tracer: &mut crate::vm::object::TraverseFn<'_>) {
            match self {
                Self::Socket { sock, send, recv } => {
                    sock.traverse(tracer);
                    send.traverse(tracer);
                    recv.traverse(tracer);
                }
                Self::Bio { incoming, outgoing } => {
                    incoming.traverse(tracer);
                    outgoing.traverse(tracer);
                }
            }
        }
    }

    impl SocketOrBio {
        fn socket_object(&self, vm: &VirtualMachine) -> PyObjectRef {
            match self {
                Self::Socket { sock, .. } => sock.clone(),
                Self::Bio { .. } => vm.ctx.none(),
            }
        }
        fn incoming(&self) -> Option<PyRef<PyMemoryBIO>> {
            match self {
                Self::Bio { incoming, .. } => Some(incoming.clone()),
                _ => None,
            }
        }
        fn recv(&self, size: usize, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            match self {
                Self::Socket { sock, recv, .. } => recv.call((sock.clone(), size), vm),
                Self::Bio { incoming, .. } => {
                    incoming.as_object().get_attr("read", vm)?.call((size,), vm)
                }
            }
        }
        fn send(&self, data: &[u8], vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            let bytes = vm.ctx.new_bytes(data.to_vec());
            match self {
                Self::Socket { sock, send, .. } => send.call((sock.clone(), bytes), vm),
                Self::Bio { outgoing, .. } => outgoing
                    .as_object()
                    .get_attr("write", vm)?
                    .call((bytes,), vm),
            }
        }
    }

    // Trust loaders can mutate before a later input fails, so invalidate on
    // both successful and exceptional exits, after their write locks drop.
    struct ContextPolicyChange<'a>(&'a PySSLContext);

    impl Drop for ContextPolicyChange<'_> {
        fn drop(&mut self) {
            self.0.invalidate_policy();
        }
    }

    #[derive(Debug)]
    struct ClientConfigSnapshot {
        config: Arc<rustls::ClientConfig>,
        context_identity: Arc<()>,
        policy_identity: Arc<()>,
    }

    // SSLSocket - represents a TLS-wrapped socket
    #[pyattr]
    #[pyclass(name = "_SSLSocket", module = "_ssl", traverse)]
    #[derive(Debug, PyPayload)]
    pub(crate) struct PySSLSocket {
        io: SocketOrBio,
        #[pytraverse(skip)]
        record_cursor: PyMutex<RecordCursor>,
        // SSL context
        context: PyRwLock<PyRef<PySSLContext>>,
        #[pytraverse(skip)]
        key_log: Arc<super::keylog::ConnectionKeyLog>,
        // Server-side or client-side
        #[pytraverse(skip)]
        server_side: bool,
        // Server hostname for SNI
        #[pytraverse(skip)]
        server_hostname: PyRwLock<Option<String>>,
        // TLS connection state
        #[pytraverse(skip)]
        connection: PyMutex<Option<TlsConnection>>,
        // Includes the saved exception while a rejected handshake sends its alert.
        state: PyMutex<TlsState>,
        #[pytraverse(skip)]
        got_eof_error: AtomicBool,
        // Session was reused (for session resumption tracking)
        #[pytraverse(skip)]
        session_was_reused: PyMutex<bool>,
        // Owner (SSLSocket instance that owns this _SSLSocket)
        owner: PyRwLock<Option<PyRef<PyWeak>>>,
        // Session for resumption
        session: PyRwLock<Option<PyObjectRef>>,
        // Client configuration used by this connection. Retained so the resulting
        // SSLSession can reuse the same verifier and client credentials.
        #[pytraverse(skip)]
        client_config: PyRwLock<Option<ClientConfigSnapshot>>,
        #[pytraverse(skip)]
        chain_builder: PyRwLock<Option<Arc<VerifiedChainBuilder>>>,
        #[pytraverse(skip)]
        verified_chain: PyRwLock<Option<Vec<Vec<u8>>>>,
        // Per-connection store containing the session selected by this connection.
        #[pytraverse(skip)]
        client_session_store: PyRwLock<Option<Arc<CapturingClientSessionStore>>>,
        // Pending TLS output buffer for non-blocking sockets
        // Stores unsent TLS bytes when sock_send() would block
        // This prevents data loss when write_tls() drains rustls' internal buffer
        // but the socket cannot accept all the data immediately
        #[pytraverse(skip)]
        pub(crate) pending_tls_output: PyMutex<Vec<u8>>,
        #[pytraverse(skip)]
        msg_state: PyMutex<super::msg::MsgState>,
        pending_msg_exc: PyMutex<Option<PyBaseExceptionRef>>,
        // Deferred client certificate verification error (for TLS 1.3)
        // Stores error message if client cert verification failed during handshake
        // Error is raised on first I/O operation after handshake
        // Using Arc to share with the certificate verifier
        #[pytraverse(skip)]
        deferred_cert_error: Arc<ParkingRwLock<Option<String>>>,
    }

    #[pyclass(with(Constructor), flags(BASETYPE))]
    impl PySSLSocket {
        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<Self>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(Self::repr_str(zelf, vm)))
        }

        // Call only for transport/protocol failures. User message callbacks
        // may raise SSLEOFError without closing the connection.
        fn remember_eof(
            &self,
            error: PyBaseExceptionRef,
            vm: &VirtualMachine,
        ) -> PyBaseExceptionRef {
            if error.fast_isinstance(PySSLEOFError::class(&vm.ctx)) {
                self.got_eof_error.store(true, Ordering::Relaxed);
            }
            error
        }

        // Check if this is BIO mode
        pub(crate) fn is_bio_mode(&self) -> bool {
            matches!(self.io, SocketOrBio::Bio { .. })
        }

        // Get incoming BIO reference (for EOF checking)
        pub(crate) fn incoming_bio(&self) -> Option<PyObjectRef> {
            self.io.incoming().map(|bio| bio.into())
        }

        pub(crate) fn transport_eof(&self) -> bool {
            self.io.incoming().is_none_or(|bio| PyMemoryBIO::eof(&bio))
        }

        /// rustls connection lock. Hold only around rustls operations, never
        /// across socket or MemoryBIO I/O.
        pub(crate) fn connection(&self) -> &PyMutex<Option<TlsConnection>> {
            &self.connection
        }

        pub(crate) fn check_write_state(&self, vm: &VirtualMachine) -> PyResult<()> {
            // Application data cannot follow our close_notify.
            if matches!(
                *self.state.lock(),
                TlsState::ShuttingDown | TlsState::ShutDown
            ) {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "cannot write after shutdown",
                    )
                    .upcast());
            }

            Ok(())
        }

        pub(crate) fn write_buffered_len(&self) -> usize {
            self.connection
                .lock()
                .as_ref()
                .map_or(0, TlsConnection::write_buffered_len)
        }

        pub(crate) fn set_write_buffered_len(&self, n: usize) {
            if let Some(conn) = self.connection.lock().as_mut() {
                conn.set_write_buffered_len(n);
            }
        }

        pub(crate) fn observe_tls(&self, write: bool, bytes: &[u8], vm: &VirtualMachine) {
            if bytes.is_empty() {
                return;
            }
            let events = self.msg_state.lock().observe(write, bytes);
            if events.is_empty() {
                return;
            }
            let callback = self.context.read().msg_callback.read().clone();
            let Some(callback) = callback else {
                return;
            };
            let conn = self
                .owner
                .read()
                .as_ref()
                .and_then(|owner| owner.upgrade())
                .unwrap_or_else(|| vm.ctx.none());
            for event in events {
                let result = callback.call(
                    (
                        conn.clone(),
                        vm.ctx.new_str(if write { "write" } else { "read" }),
                        vm.ctx.new_int(event.version),
                        vm.ctx.new_int(event.content_type),
                        vm.ctx.new_int(event.msg_type),
                        vm.ctx.new_bytes(event.data),
                    ),
                    vm,
                );
                if let Err(exc) = result {
                    let mut pending = self.pending_msg_exc.lock();
                    if pending.is_none() {
                        *pending = Some(exc);
                    }
                }
            }
        }

        pub(crate) fn take_msg_exc(&self) -> Option<PyBaseExceptionRef> {
            self.pending_msg_exc.lock().take()
        }

        // Check for deferred certificate verification errors (TLS 1.3)
        // If an error exists, raise it and clear it from storage
        fn check_deferred_cert_error(&self, vm: &VirtualMachine) -> PyResult<()> {
            let error_opt = self.deferred_cert_error.read().clone();
            if let Some(error_msg) = error_opt {
                // Clear the error so it's only raised once
                *self.deferred_cert_error.write() = None;
                // Raise OSError with the stored error message
                return Err(vm.new_os_error(error_msg));
            }
            Ok(())
        }

        // Get socket timeout as Duration
        pub(crate) fn get_socket_timeout(&self, vm: &VirtualMachine) -> PyResult<Option<Duration>> {
            if self.is_bio_mode() {
                return Ok(None);
            }

            // Get timeout from socket
            let timeout_obj = self
                .io
                .socket_object(vm)
                .get_attr("gettimeout", vm)?
                .call((), vm)?;

            // timeout can be None (blocking), 0.0 (non-blocking), or positive float
            if vm.is_none(&timeout_obj) {
                // None means blocking forever
                Ok(None)
            } else {
                let timeout_float: f64 = timeout_obj.try_into_value(vm)?;
                if timeout_float <= 0.0 {
                    // 0 means non-blocking
                    Ok(Some(Duration::from_secs(0)))
                } else {
                    // Positive timeout
                    Ok(Some(Duration::from_secs_f64(timeout_float)))
                }
            }
        }

        // Create and store a session object after successful handshake
        fn create_session_after_handshake(&self, was_resumed: bool, vm: &VirtualMachine) {
            // Only create session for client-side connections
            if self.server_side {
                return;
            }

            // Get server hostname
            let server_name = self.server_hostname.read().clone();
            let previous_session = self.session.read().clone();

            // Try to get session data from context's session cache
            // IMPORTANT: Acquire and release locks quickly to avoid deadlock
            let session_cache_arc = self.context.read().client_session_cache.clone();

            let cached_session_data = if let Some(ref name) = server_name {
                let key = name.as_bytes().to_vec();

                // Clone the data we need while holding the lock, then immediately release
                let session_data_opt = {
                    let cache_guard = session_cache_arc.read();
                    cache_guard.get(&key).cloned() // Clone Arc<PyMutex<SessionData>>
                }; // Lock released here

                if let Some(session_data_arc) = session_data_opt {
                    session_data_arc.lock().clone()
                } else {
                    SessionData::new(name, 7200)
                }
            } else {
                SessionData::new("", 7200)
            };

            let session_data = if was_resumed {
                previous_session
                    .as_ref()
                    .and_then(|session| session.downcast_ref::<PySSLSession>())
                    .map_or(cached_session_data, |session| SessionData {
                        server_name: server_name.clone().unwrap_or_default(),
                        session_id: session.session_id.clone(),
                        creation_time: session.creation_time,
                        lifetime: session.lifetime,
                    })
            } else {
                cached_session_data
            };

            let rustls_server_name = server_name.and_then(|name| ServerName::try_from(name).ok());
            let protocol_version = self
                .connection
                .lock()
                .as_ref()
                .and_then(|connection| connection.protocol_version());
            let session_kind = match protocol_version {
                Some(rustls::ProtocolVersion::TLSv1_2) => ClientSessionKind::Tls12,
                Some(rustls::ProtocolVersion::TLSv1_3) => ClientSessionKind::Tls13,
                _ => return,
            };

            let Some(config_snapshot) = self.client_config.write().take() else {
                return;
            };
            let Some(session_store) = self.client_session_store.write().take() else {
                return;
            };

            let session = PySSLSession {
                context_identity: config_snapshot.context_identity,
                policy_identity: config_snapshot.policy_identity,
                client_config: config_snapshot.config,
                chain_builder: self
                    .chain_builder
                    .read()
                    .clone()
                    .expect("connection configured"),
                session_store,
                server_name: rustls_server_name,
                kind: session_kind,
                session_id: session_data.session_id,
                creation_time: session_data.creation_time,
                lifetime: session_data.lifetime,
                has_ticket: true,
            };

            let py_session = session.into_pyobject(vm);

            *self.session.write() = Some(py_session);
        }

        /// Retain the verified path and publish its selected capath anchor.
        fn record_verified_chain(&self, was_resumed: bool) {
            let Some(builder) = self.chain_builder.read().clone() else {
                return;
            };
            // Like SSL_get0_verified_chain, resumption has no newly verified
            // path. The peer certificate remains available separately. If the
            // peer declined resumption, build the full handshake's path below.
            if was_resumed {
                *self.verified_chain.write() = None;
                return;
            }
            let chain = self.connection.lock().as_ref().and_then(|conn| {
                builder.build(
                    conn.peer_certificates()?,
                    rustls::pki_types::UnixTime::now(),
                )
            });
            *self.verified_chain.write() = chain;
            let Some(anchor) = self
                .verified_chain
                .read()
                .as_ref()
                .and_then(|chain| chain.last())
                .cloned()
            else {
                return;
            };
            let context = self.context.read();
            let mut root_certs = context.root_certs.write();
            let mut ca_certs_der = context.ca_certs_der.write();
            if !ca_certs_der.contains(&anchor) && builder.root_der.contains(&anchor) {
                let is_ca = cert::is_ca_certificate(&anchor);
                ca_certs_der.push(anchor.clone());
                let _ = root_certs.add(anchor.into());
                *context.x509_cert_count.write() += 1;
                if is_ca {
                    *context.ca_cert_count.write() += 1;
                }
            }
        }

        fn complete_handshake(&self, vm: &VirtualMachine) {
            *self.state.lock() = TlsState::Connected;

            // Check if session was resumed - get value and release lock immediately
            let was_resumed = self
                .connection
                .lock()
                .as_ref()
                .is_some_and(|conn| conn.handshake_kind() == Some(HandshakeKind::Resumed));

            *self.session_was_reused.lock() = was_resumed;

            // Update context session statistics if server-side
            if self.server_side {
                let context = self.context.read();
                // Increment accept count for every successful server handshake
                context.accept_count.fetch_add(1, Ordering::SeqCst);
                // Increment hits count if session was resumed
                if was_resumed {
                    context.session_hits.fetch_add(1, Ordering::SeqCst);
                }
            }

            self.record_verified_chain(was_resumed);

            self.create_session_after_handshake(was_resumed, vm);
        }

        // Internal implementation with timeout control
        pub(crate) fn sock_wait_for_io_impl(
            &self,
            wait_kind: SockWaitKind,
            vm: &VirtualMachine,
        ) -> PyResult<bool> {
            if self.is_bio_mode() {
                // BIO mode doesn't use select
                return Ok(false);
            }

            #[cfg(target_arch = "wasm32")]
            {
                let _ = (wait_kind, vm);
                return Ok(false);
            }

            #[cfg(not(target_arch = "wasm32"))]
            {
                // Get timeout
                let timeout = self.get_socket_timeout(vm)?;

                // Check for non-blocking mode (timeout = 0)
                if let Some(t) = timeout
                    && t.is_zero()
                {
                    // Non-blocking mode - don't use select
                    return Ok(false);
                }

                // Use select with the effective timeout
                let py_socket: PyRef<PySocket> = self.io.socket_object(vm).try_into_value(vm)?;
                let socket = py_socket
                    .sock_snapshot()
                    .map_err(|e| vm.new_os_error(format!("Failed to get socket: {e}")))?;

                sock_wait(&socket, wait_kind, timeout, vm)
            }
        }

        // Internal implementation with explicit timeout override
        pub(crate) fn sock_wait_for_io_with_timeout(
            &self,
            wait_kind: SockWaitKind,
            timeout: Option<core::time::Duration>,
            vm: &VirtualMachine,
        ) -> PyResult<bool> {
            if self.is_bio_mode() {
                // BIO mode doesn't use select
                return Ok(false);
            }

            #[cfg(target_arch = "wasm32")]
            {
                let _ = (wait_kind, timeout, vm);
                return Ok(false);
            }

            #[cfg(not(target_arch = "wasm32"))]
            {
                if let Some(t) = timeout
                    && t.is_zero()
                {
                    // Non-blocking mode - don't use select
                    return Ok(false);
                }

                let py_socket: PyRef<PySocket> = self.io.socket_object(vm).try_into_value(vm)?;
                let socket = py_socket
                    .sock_snapshot()
                    .map_err(|e| vm.new_os_error(format!("Failed to get socket: {e}")))?;

                sock_wait(&socket, wait_kind, timeout, vm).map_err(|e| e.into_pyexception(vm))
            }
        }

        fn handshake_completed(&self) -> bool {
            matches!(
                *self.state.lock(),
                TlsState::Connected | TlsState::ShuttingDown | TlsState::ShutDown
            )
        }

        fn reject_connection(
            &self,
            error: PyBaseExceptionRef,
            bytes: Vec<u8>,
            vm: &VirtualMachine,
        ) {
            self.observe_tls(true, &bytes, vm);
            self.pending_tls_output.lock().extend_from_slice(&bytes);
            *self.state.lock() = TlsState::SendingAlert { error };
        }

        /// Receive ClientHello and select the context before rustls can generate
        /// ServerHello. Keep protocol progress across non-blocking retries.
        fn accept_client_hello(&self, vm: &VirtualMachine) -> PyResult<Option<Accepted>> {
            loop {
                // Never hold the state lock across Python callbacks or I/O.
                // Reentrant handshake calls see an in-progress operation.
                let state = core::mem::replace(&mut *self.state.lock(), TlsState::InProgress);
                match state {
                    TlsState::WaitingForClientHello(mut acceptor) => {
                        match acceptor.accept() {
                            Ok(Some(accepted)) => {
                                let name = accepted.client_hello().server_name().map(str::to_owned);
                                if let Err((description, error)) =
                                    self.invoke_sni_callback(name.as_deref(), vm)
                                {
                                    self.reject_connection(
                                        error,
                                        super::handshake::sni_alert(description),
                                        vm,
                                    );
                                    continue;
                                }
                                return Ok(Some(accepted));
                            }
                            Err((error, mut alert)) => {
                                let mut bytes = Vec::new();
                                // Vec writes cannot fail.
                                let _ = alert.write_all(&mut bytes);
                                let error = if matches!(error, rustls::Error::InvalidMessage(_)) {
                                    SslError::PreauthData
                                } else {
                                    SslError::from_rustls(error)
                                };
                                self.reject_connection(error.into_py_err(vm), bytes, vm);
                                continue;
                            }
                            Ok(None) => {}
                        }
                        let read = (|| {
                            if self.sock_wait_for_io_impl(SockWaitKind::Read, vm)? {
                                return Err(timeout_error_msg(
                                    vm,
                                    "The handshake operation timed out".to_owned(),
                                )
                                .upcast());
                            }
                            let bytes = self.sock_recv_at_most_one_tls_record(vm).map_err(|e| {
                                if is_blocking_io_error(&e, vm) {
                                    create_ssl_want_read_error(vm).upcast()
                                } else {
                                    e
                                }
                            })?;
                            if bytes.as_bytes().is_empty() {
                                return Err(
                                    if self.is_bio_mode()
                                        && !self
                                            .io
                                            .incoming()
                                            .as_ref()
                                            .is_some_and(|bio| PyMemoryBIO::eof(bio))
                                    {
                                        create_ssl_want_read_error(vm).upcast()
                                    } else {
                                        SslError::Eof.into_py_err(vm)
                                    },
                                );
                            }
                            self.observe_tls(false, bytes.as_bytes(), vm);
                            super::handshake::feed_acceptor(&mut acceptor, bytes.as_bytes())
                                .map_err(|e| e.into_pyexception(vm))?;
                            Ok(())
                        })();
                        *self.state.lock() = TlsState::WaitingForClientHello(acceptor);
                        read.map_err(|error| self.remember_eof(error, vm))?;
                    }
                    TlsState::SendingAlert { error } => {
                        if let Err(output_error) = self.flush_pending_tls_output(vm, None) {
                            *self.state.lock() = TlsState::SendingAlert { error };
                            return Err(output_error);
                        }
                        // Once the alert is sent, do not retain the exception:
                        // its traceback can point back to this SSL object.
                        *self.state.lock() = TlsState::Failed;
                        return Err(self.remember_eof(error, vm));
                    }
                    TlsState::Failed => {
                        *self.state.lock() = TlsState::Failed;
                        return Err(self.remember_eof(create_ssl_eof_error(vm).upcast(), vm));
                    }
                    state @ (TlsState::Handshaking
                    | TlsState::Connected
                    | TlsState::ShuttingDown
                    | TlsState::ShutDown) => {
                        *self.state.lock() = state;
                        return Ok(None);
                    }
                    TlsState::InProgress => {
                        return Err(vm.new_value_error("handshake already in progress"));
                    }
                }
            }
        }

        /// Invoke SNI without any connection or state locks held. The alert is
        /// returned separately from the local exception so the peer gets the
        /// correct wire error before this operation reports failure.
        fn invoke_sni_callback(
            &self,
            sni_name: Option<&str>,
            vm: &VirtualMachine,
        ) -> Result<(), (u8, PyBaseExceptionRef)> {
            let callback = self.context.read().sni_callback.read().clone();
            let Some(callback) = callback else {
                return Ok(());
            };
            let failed = || {
                SslError::create_ssl_error_with_reason(
                    vm,
                    Some("SSL"),
                    "CALLBACK_FAILED",
                    "[SSL: CALLBACK_FAILED] callback failed",
                )
            };
            let ssl_sock = self
                .owner
                .read()
                .as_ref()
                .and_then(|owner| owner.upgrade())
                .ok_or_else(|| {
                    (
                        80,
                        SslError::create_ssl_error_with_reason(
                            vm,
                            Some("SSL"),
                            "PARSE_TLSEXT",
                            "[SSL: PARSE_TLSEXT] SNI callback owner is no longer available",
                        ),
                    )
                })?;
            let server_name: PyObjectRef =
                sni_name.map_or_else(|| vm.ctx.none(), |name| vm.ctx.new_str(name).into());
            let context: PyObjectRef = self.context.read().clone().into();
            let result = callback
                .call((ssl_sock, server_name, context), vm)
                .map_err(|exc| {
                    vm.run_unraisable(exc, Some("in ssl servername callback".to_owned()), callback);
                    (40, failed())
                })?;
            if vm.is_none(&result) {
                return Ok(());
            }
            match result.try_to_value::<i32>(vm) {
                Ok(alert) => Err((alert as u8, failed())),
                Err(exc) => {
                    vm.run_unraisable(exc, None, result);
                    Err((80, failed()))
                }
            }
        }

        // Transport dispatch is shared by handshake, application data, alerts
        // and shutdown, bypassing SSLSocket overrides that would reenter TLS.
        pub(crate) fn sock_recv(&self, size: usize, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            self.io.recv(size, vm)
        }

        // Helper to receive data for at most one TLS record.
        // May return incomplete data but never returns more when completes a
        // previously incomplete TLS record.
        pub(crate) fn sock_recv_at_most_one_tls_record(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<PyBytesRef> {
            let obj_to_bytes = |bytes_obj| {
                PyBytesRef::try_from_object(vm, bytes_obj)
                    .map_err(|_| vm.new_os_error("Expected bytes from recv"))
            };

            let (mut collected, remaining) = if self.record_cursor.lock().in_header() {
                let want = self.record_cursor.lock().want();
                let bytes = obj_to_bytes(self.sock_recv(want, vm)?)?;
                self.record_cursor.lock().consume(bytes.as_bytes());
                if self.record_cursor.lock().in_header() {
                    return Ok(bytes);
                }
                let remaining = self.record_cursor.lock().want();
                if remaining == 0 {
                    return Ok(bytes);
                }
                (Some(bytes.as_bytes().to_vec()), remaining)
            } else {
                (None, self.record_cursor.lock().want())
            };
            let bytes = match self.sock_recv(remaining, vm) {
                Ok(bytes) => obj_to_bytes(bytes)?,
                Err(error) => {
                    // Header bytes already consumed must reach the TLS parser,
                    // even if the body is not yet available on a nonblocking socket.
                    if (is_blocking_io_error(&error, vm)
                        || error.fast_isinstance(vm.ctx.exceptions.timeout_error))
                        && let Some(header) = collected
                    {
                        return Ok(vm.ctx.new_bytes(header));
                    }
                    return Err(error);
                }
            };
            self.record_cursor.lock().consume(bytes.as_bytes());
            if let Some(collected) = collected.as_mut() {
                collected.extend_from_slice(bytes.as_bytes());
            }
            Ok(collected.map_or(bytes, |bytes| vm.ctx.new_bytes(bytes)))
        }

        pub(crate) fn sock_send(&self, data: &[u8], vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            self.io.send(data, vm)
        }

        /// Resume pending output identically for socket and MemoryBIO transports.
        pub(crate) fn flush_pending_tls_output(
            &self,
            vm: &VirtualMachine,
            deadline: Option<std::time::Instant>,
        ) -> PyResult<()> {
            let mut pending = self.pending_tls_output.lock();
            while !pending.is_empty() {
                let timeout = if let Some(deadline) = deadline {
                    Some(
                        deadline
                            .checked_duration_since(std::time::Instant::now())
                            .ok_or_else(|| {
                                timeout_error_msg(vm, "The write operation timed out".to_owned())
                                    .upcast()
                            })?,
                    )
                } else {
                    self.get_socket_timeout(vm)?
                };
                if self.sock_wait_for_io_with_timeout(SockWaitKind::Write, timeout, vm)? {
                    return Err(
                        timeout_error_msg(vm, "The write operation timed out".to_owned()).upcast(),
                    );
                }
                let result = self.sock_send(&pending, vm).map_err(|e| {
                    if is_blocking_io_error(&e, vm) {
                        create_ssl_want_write_error(vm).upcast()
                    } else {
                        e
                    }
                })?;
                let count = result.try_to_value::<usize>(vm)?;
                if count == 0 {
                    return Err(create_ssl_want_write_error(vm).upcast());
                }
                pending.drain(..count);
            }
            Ok(())
        }

        /// Helper: Prepare TLS versions from context settings
        fn prepare_tls_versions(&self) -> &'static [&'static rustls::SupportedProtocolVersion] {
            let ctx = self.context.read();
            let min_ver = *ctx.minimum_version.read();
            let max_ver = *ctx.maximum_version.read();
            let options = *ctx.options.read();
            rustpython_host_env::ssl::rustls_versions(min_ver, max_ver, options)
        }

        /// Helper: Prepare KX groups (ECDH curve) from context settings
        fn prepare_kx_groups(&self) -> Option<Vec<&'static dyn SupportedKxGroup>> {
            let ctx = self.context.read();
            let kx_groups = ctx.kx_groups.read().clone();
            let suite_b_kx_groups = ctx.suite_b_kx_groups.read().clone();
            drop(ctx);

            if kx_groups.is_some() {
                kx_groups
            } else {
                // A SUITEB* cipher string pins its own groups, and nothing
                // else asked for a curve.
                suite_b_kx_groups
            }
        }

        /// Helper: Prepare all common protocol settings (versions, KX groups, ciphers, ALPN)
        fn prepare_protocol_settings(&self) -> ProtocolSettings {
            let ctx = self.context.read();
            let versions = self.prepare_tls_versions();
            let kx_groups = self.prepare_kx_groups();
            let cipher_suites = ctx.selected_ciphers.read().clone();
            let alpn_protocols = ctx.alpn_protocols.read().clone();

            ProtocolSettings {
                versions,
                kx_groups,
                cipher_suites,
                server_sigalgs: ctx.server_sigalgs.read().clone(),
                alpn_protocols,
            }
        }

        /// Initialize server-side TLS connection with configuration
        ///
        /// This method handles all server-side setup including:
        /// - Certificate and key validation
        /// - Client authentication configuration
        /// - SNI (Server Name Indication) setup
        /// - ALPN protocol negotiation
        /// - Session resumption configuration
        ///
        /// Continue the accepted ClientHello using the context selected by SNI.
        fn initialize_server_connection(
            &self,
            conn_guard: &mut Option<TlsConnection>,
            accepted: Accepted,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let ctx = self.context.read();
            let policy_identity = ctx.policy_identity.read().clone();
            let cert_keys = ctx.cert_keys.read();

            if cert_keys.is_empty() {
                return Err(vm.new_value_error(
                    "Server-side connection requires certificate and key (use load_cert_chain)",
                ));
            }

            // Clone cert_keys for use in config
            // PrivateKeyDer doesn't implement Clone, use clone_key()
            let cert_keys_clone: Vec<CertKeyPair> = cert_keys
                .iter()
                .map(|(ck, pk)| (ck.clone(), pk.clone_key()))
                .collect();
            drop(cert_keys);

            // Prepare common protocol settings (TLS versions, ECDH curve, cipher suites, ALPN)
            let protocol_settings = self.prepare_protocol_settings();
            let min_ver = *ctx.minimum_version.read();

            // Check if client certificate verification is required
            let verify_mode = *ctx.verify_mode.read();
            let (root_store, ca_certs_der) = ctx.verification_roots();
            let pha_enabled = *ctx.post_handshake_auth.read();

            // Check if TLS 1.3 is being used
            let is_tls13 = min_ver >= PROTO_TLSv1_3;

            // For TLS 1.3: always use deferred validation for client certificates
            // For TLS 1.2: use immediate validation during handshake
            let use_deferred_validation = is_tls13
                && !pha_enabled
                && (verify_mode == CERT_REQUIRED || verify_mode == CERT_OPTIONAL);

            // For TLS 1.3 + PHA: if PHA is enabled, don't request cert in initial handshake
            // The certificate will be requested later via verify_client_post_handshake()
            let request_initial_cert = if pha_enabled {
                // PHA enabled: don't request cert initially (will use PHA later)
                false
            } else if verify_mode == CERT_REQUIRED || verify_mode == CERT_OPTIONAL {
                // PHA not enabled or TLS 1.2: request cert in initial handshake
                true
            } else {
                // CERT_NONE
                false
            };

            // Certificate selection uses the actual ClientHello after SNI has
            // selected the context, including multi-certificate configurations.
            let cert_keys_only = cert_keys_clone.iter().map(|(ck, _)| ck.clone()).collect();
            let cert_resolver: Option<Arc<dyn ResolvesServerCert>> = Some(Arc::new(
                MultiCertResolver::new(cert_keys_only, protocol_settings.server_sigalgs.as_deref()),
            ));

            // Extract cert_chain and private_key from first cert_key
            //
            // Note: Since we always use cert_resolver now, these values won't actually be used
            // by create_server_config. But we still need to provide them for the API signature.
            let (first_cert_key, _) = &cert_keys_clone[0];
            let certs_clone = first_cert_key.cert.clone();

            // Provide a dummy key since cert_resolver will handle cert selection
            let key_clone = PrivateKeyDer::Pkcs8(Vec::new().into());

            // Get shared server session storage and ticketer from context
            let server_session_storage = ctx.rustls_server_session_store.clone();
            let server_ticketer = ctx.server_ticketer.clone();

            // Build server config using compat helper
            let config_options = ServerConfigOptions {
                protocol_settings,
                ca_certs_der,
                cert_chain: certs_clone,
                private_key: key_clone,
                root_store: if request_initial_cert {
                    Some(root_store)
                } else {
                    None
                },
                request_client_cert: request_initial_cert,
                use_deferred_validation,
                cert_resolver,
                deferred_cert_error: if use_deferred_validation {
                    Some(self.deferred_cert_error.clone())
                } else {
                    None
                },
                session_storage: Some(server_session_storage),
                ticketer: Some(server_ticketer),
            };

            // A capath may gain hashed entries between connections, so only
            // cache configurations whose trust store is context-owned.
            // A deferred verifier owns this connection's error slot, so it
            // must never be reused by another connection.
            let cache_server_config =
                !use_deferred_validation && ctx.capath_state.read().directories.is_empty();
            let cached_config_arc = if cache_server_config {
                ctx.server_config
                    .read()
                    .as_ref()
                    .filter(|(policy, _)| Arc::ptr_eq(policy, &policy_identity))
                    .map(|(_, config)| config.clone())
            } else {
                None
            };
            drop(ctx);

            let (mut config_arc, chain_builder) = if let Some(cached) = cached_config_arc {
                cached
            } else {
                let config = create_server_config(config_options).map_err(|e| {
                    vm.new_os_subtype_error(PySSLError::class(&vm.ctx).to_owned(), None, e)
                        .upcast()
                })?;

                if cache_server_config {
                    let ctx = self.context.read();
                    *ctx.server_config.write() = Some((policy_identity, config.clone()));
                }

                config
            };
            *self.chain_builder.write() = Some(chain_builder);

            // The cache contains only context-owned configuration, never a
            // particular connection's mutable keylog routing.
            Arc::make_mut(&mut config_arc).key_log = self.key_log.clone();
            match accepted.into_connection(config_arc) {
                Ok(mut conn) => {
                    conn.set_buffer_limit(TLS_IO_BUFFER_LIMIT);
                    *conn_guard = Some(TlsConnection::new(Connection::Server(conn)));
                    *self.state.lock() = TlsState::Handshaking;
                }
                Err((error, alert)) => {
                    let bytes =
                        rustpython_host_env::ssl::handshake::initial_handshake_alert(&error, alert)
                            .map_err(|e| e.into_pyexception(vm))?;
                    self.reject_connection(SslError::from_rustls(error).into_py_err(vm), bytes, vm);
                    self.accept_client_hello(vm)?;
                }
            }

            Ok(())
        }

        #[pymethod]
        fn do_handshake(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()> {
            if zelf.got_eof_error.load(Ordering::Relaxed) {
                return Err(create_ssl_eof_error(vm).upcast());
            }
            // Check if handshake already done
            if zelf.handshake_completed() {
                return Ok(());
            }

            let accepted = zelf.accept_client_hello(vm)?;
            let mut conn_guard = zelf.connection.lock();

            // Initialize connection if not already done
            if conn_guard.is_none() {
                if zelf.server_side {
                    if let Err(error) = zelf.initialize_server_connection(
                        &mut conn_guard,
                        accepted
                            .ok_or_else(|| vm.new_value_error("TLS connection is not available"))?,
                        vm,
                    ) {
                        drop(conn_guard);
                        if matches!(
                            *zelf.state.lock(),
                            TlsState::SendingAlert { .. } | TlsState::Failed
                        ) {
                            return Err(error);
                        }
                        zelf.reject_connection(error, super::handshake::sni_alert(40), vm);
                        return zelf.accept_client_hello(vm).map(|_| ());
                    }
                } else {
                    // Client-side connection. Capture policy before reading any
                    // settings; mutations during construction invalidate this snapshot.
                    let ctx = zelf.context.read();
                    let policy_identity = ctx.policy_identity.read().clone();
                    let has_capath = !ctx.capath_state.read().directories.is_empty();

                    // Prepare common protocol settings (TLS versions, ECDH curve, cipher suites, ALPN)
                    let protocol_settings = zelf.prepare_protocol_settings();

                    // Clone values we need before building config
                    let verify_mode = *ctx.verify_mode.read();
                    let (root_store_clone, ca_certs_der_clone) = ctx.verification_roots();

                    // For client mTLS: extract cert_chain and private_key from first cert_key (if any)
                    // Now we store both CertifiedKey and PrivateKeyDer as tuple
                    let cert_keys_guard = ctx.cert_keys.read();
                    let (cert_chain_clone, private_key_opt) = if !cert_keys_guard.is_empty() {
                        let (first_cert_key, private_key) = &cert_keys_guard[0];
                        let certs = first_cert_key.cert.clone();
                        (certs, Some(private_key.clone_key()))
                    } else {
                        (Vec::new(), None)
                    };
                    drop(cert_keys_guard);

                    let check_hostname = *ctx.check_hostname.read();
                    let check_common_name =
                        *ctx.host_flags.read() & HOSTFLAG_NEVER_CHECK_SUBJECT == 0;
                    let verify_flags = *ctx.verify_flags.read();
                    let context_identity = ctx.context_identity.clone();

                    let session_cache = ctx.client_session_cache.clone();

                    // Get CRLs for revocation checking
                    let crls_clone = ctx.crls.read().clone();

                    // Drop ctx early to avoid borrow conflicts
                    drop(ctx);

                    // Parse server name for SNI
                    // Convert to ServerName
                    use rustls::pki_types::ServerName;
                    let hostname_opt = zelf.server_hostname.read().clone();

                    let server_name = if let Some(ref hostname) = hostname_opt {
                        // Use the provided hostname for SNI
                        ServerName::try_from(hostname.clone()).map_err(|e| {
                            vm.new_value_error(format!("Invalid server hostname: {e:?}"))
                        })?
                    } else {
                        // When server_hostname=None, use an IP address to suppress SNI
                        // no hostname = no SNI extension
                        ServerName::IpAddress(
                            core::net::IpAddr::V4(core::net::Ipv4Addr::LOCALHOST).into(),
                        )
                    };

                    let explicit_session = zelf.session.read().clone();
                    let explicit_session = explicit_session
                        .as_ref()
                        .map(|session| {
                            let session = session
                                .downcast_ref::<PySSLSession>()
                                .ok_or_else(|| vm.new_type_error("Value is not a SSLSession."))?;
                            if !Arc::ptr_eq(&session.context_identity, &context_identity) {
                                return Err(
                                    vm.new_value_error("Session refers to a different SSLContext.")
                                );
                            }
                            Ok(session)
                        })
                        .transpose()?;
                    let reusable_session = explicit_session.filter(|session| {
                        !has_capath
                            && Arc::ptr_eq(&session.policy_identity, &policy_identity)
                            && session.server_name.as_ref() == Some(&server_name)
                    });
                    let session_store = Arc::new(CapturingClientSessionStore::new(session_cache));
                    let (mut config, chain_builder) = if let Some(session) = reusable_session {
                        session.session_store.transfer_session(
                            &session_store,
                            &server_name,
                            session.kind,
                        );
                        let mut config = (*session.client_config).clone();
                        config.resumption =
                            rustls::client::Resumption::store(session_store.clone());
                        (Arc::new(config), session.chain_builder.clone())
                    } else {
                        let config_options = ClientConfigOptions {
                            protocol_settings,
                            root_store: Some(root_store_clone),
                            ca_certs_der: ca_certs_der_clone,
                            cert_chain: if !cert_chain_clone.is_empty() {
                                Some(cert_chain_clone)
                            } else {
                                None
                            },
                            private_key: private_key_opt,
                            verify_server_cert: verify_mode != CERT_NONE,
                            check_hostname,
                            check_common_name,
                            verify_flags,
                            session_store: Some(session_store.clone()),
                            crls: crls_clone,
                        };
                        create_client_config(config_options).map_err(|e| {
                            vm.new_os_subtype_error(PySSLError::class(&vm.ctx).to_owned(), None, e)
                                .upcast()
                        })?
                    };
                    Arc::make_mut(&mut config).key_log = zelf.key_log.clone();

                    *zelf.chain_builder.write() = Some(chain_builder);
                    *zelf.client_config.write() = Some(ClientConfigSnapshot {
                        config: config.clone(),
                        context_identity,
                        policy_identity,
                    });
                    *zelf.client_session_store.write() = Some(session_store);

                    let mut conn = ClientConnection::new(config, server_name).map_err(|e| {
                        vm.new_value_error(format!("Failed to create client connection: {e}"))
                    })?;
                    conn.set_buffer_limit(TLS_IO_BUFFER_LIMIT);

                    *conn_guard = Some(TlsConnection::new(Connection::Client(conn)));
                }
            }
            drop(conn_guard);

            // Perform the actual handshake by exchanging data with the socket/BIO
            let handshake_result = ssl_do_handshake(zelf, vm);
            if let Err(error @ (SslError::Rustls(_) | SslError::PreauthData)) = handshake_result {
                // rustls queued the fatal alert while processing the failing
                // record. Retain it and the original error across output retries.
                let bytes = zelf
                    .connection
                    .lock()
                    .as_mut()
                    .and_then(|conn| conn.drain_tls().ok())
                    .unwrap_or_default();
                zelf.reject_connection(error.into_py_err(vm), bytes, vm);
                return zelf.accept_client_hello(vm).map(|_| ());
            }
            handshake_result.map_err(|e| zelf.remember_eof(e.into_py_err(vm), vm))?;
            if let Some(exc) = zelf.take_msg_exc() {
                return Err(exc);
            }
            zelf.complete_handshake(vm);
            Ok(())
        }

        #[pymethod]
        fn read(
            zelf: &Py<Self>,
            len: OptionalArg<isize>,
            buffer: OptionalArg<ArgMemoryBuffer>,
            vm: &VirtualMachine,
        ) -> PyResult {
            // Convert len to usize, defaulting to 1024 if not provided
            // -1 means read all available data (treat as large buffer size)
            let len_val = len.unwrap_or(PEM_BUFSIZE as isize);
            let mut len = if len_val == -1 {
                // -1 is only valid when a buffer is provided
                match &buffer {
                    OptionalArg::Present(buf_arg) => buf_arg.len(),
                    OptionalArg::Missing => {
                        return Err(vm.new_value_error("negative read length"));
                    }
                }
            } else if len_val < 0 {
                return Err(vm.new_value_error("negative read length"));
            } else {
                len_val as usize
            };

            // if buffer is provided, limit len to buffer size
            if let OptionalArg::Present(buf_arg) = &buffer {
                let buf_len = buf_arg.len();
                if len_val <= 0 || len > buf_len {
                    len = buf_len;
                }
            }

            if zelf.got_eof_error.load(Ordering::Relaxed) {
                return Err(create_ssl_eof_error(vm).upcast());
            }

            // return empty bytes immediately for len=0
            if len == 0 {
                return match buffer {
                    OptionalArg::Present(_) => Ok(vm.ctx.new_int(0).into()),
                    OptionalArg::Missing => Ok(vm.ctx.new_bytes(vec![]).into()),
                };
            }

            // Ensure handshake is done - if not, complete it first
            // This matches OpenSSL behavior where SSL_read() auto-completes handshake
            if !zelf.handshake_completed() {
                Self::do_handshake(zelf, vm)?;
            }

            // Check if connection has been shut down
            // Only block after shutdown is COMPLETED, not during shutdown process
            if matches!(*zelf.state.lock(), TlsState::ShutDown) {
                return Err(vm
                    .new_os_subtype_error(
                        PySSLError::class(&vm.ctx).to_owned(),
                        None,
                        "cannot read after shutdown",
                    )
                    .upcast());
            }

            // Helper function to handle return value based on buffer presence
            let return_data = |mut data: Vec<u8>,
                               buffer_arg: &OptionalArg<ArgMemoryBuffer>,
                               vm: &VirtualMachine|
             -> PyResult<PyObjectRef> {
                match buffer_arg {
                    OptionalArg::Present(buf_arg) => {
                        // Write into buffer and return number of bytes written
                        let n = data.len();
                        if n > 0 {
                            let mut buf = buf_arg.borrow_buf_mut();
                            let buf_slice = &mut *buf;
                            let copy_len = n.min(buf_slice.len());
                            buf_slice[..copy_len].copy_from_slice(&data[..copy_len]);
                        }
                        Ok(vm.ctx.new_int(n).into())
                    }
                    OptionalArg::Missing => {
                        // Return bytes object
                        data.shrink_to_fit();
                        Ok(vm.ctx.new_bytes(data).into())
                    }
                }
            };

            // Use compat layer for unified read logic with proper EOF handling
            // This matches SSL_read_ex() approach
            let mut buf = vm.new_zeroed_bytes(len)?;
            let read_result = crate::ssl::compat::ssl_read(zelf, &mut buf, vm);
            match read_result {
                Ok(n) => {
                    // Check for deferred certificate verification errors (TLS 1.3)
                    // Must be checked AFTER ssl_read, as the error is set during I/O
                    zelf.check_deferred_cert_error(vm)?;
                    if let Some(exc) = zelf.take_msg_exc() {
                        return Err(exc);
                    }
                    buf.truncate(n);
                    return_data(buf, &buffer, vm)
                }
                Err(error) if error.is_eof() => {
                    // If plaintext is still buffered, return it before EOF.
                    let pending = {
                        let mut conn_guard = zelf.connection.lock();
                        let conn = match conn_guard.as_mut() {
                            Some(conn) => conn,
                            None => {
                                return Err(
                                    zelf.remember_eof(create_ssl_eof_error(vm).upcast(), vm)
                                );
                            }
                        };
                        conn.pending_plaintext()
                    };
                    if pending > 0 {
                        let mut buf = vec![0u8; pending.min(len)];
                        let read_retry = crate::ssl::compat::ssl_read(zelf, &mut buf, vm);
                        if let Ok(n) = read_retry {
                            buf.truncate(n);
                            return return_data(buf, &buffer, vm);
                        }
                    }
                    // EOF occurred in violation of protocol (unexpected closure)
                    Err(zelf.remember_eof(create_ssl_eof_error(vm).upcast(), vm))
                }
                Err(error) if error.is_zero_return() => {
                    // If plaintext is still buffered, return it before clean EOF.
                    let pending = {
                        let mut conn_guard = zelf.connection.lock();
                        let conn = match conn_guard.as_mut() {
                            Some(conn) => conn,
                            None => return Err(create_ssl_zero_return_error(vm).upcast()),
                        };
                        conn.pending_plaintext()
                    };
                    if pending > 0 {
                        let mut buf = vec![0u8; pending.min(len)];
                        let read_retry = crate::ssl::compat::ssl_read(zelf, &mut buf, vm);
                        if let Ok(n) = read_retry {
                            buf.truncate(n);
                            return return_data(buf, &buffer, vm);
                        }
                    }
                    // Clean closure via close_notify from peer.
                    // If we already sent close_notify (unwrap was called),
                    // raise SSLZeroReturnError (bidirectional shutdown).
                    // Otherwise return empty bytes, which callers (asyncore,
                    // asyncio sslproto) interpret as EOF.
                    if matches!(
                        *zelf.state.lock(),
                        TlsState::ShuttingDown | TlsState::ShutDown
                    ) {
                        Err(create_ssl_zero_return_error(vm).upcast())
                    } else {
                        return_data(vec![], &buffer, vm)
                    }
                }
                Err(crate::ssl::compat::SslError::WantRead) => {
                    // Non-blocking mode: would block
                    Err(create_ssl_want_read_error(vm).upcast())
                }
                Err(crate::ssl::compat::SslError::WantWrite) => {
                    // Non-blocking mode: would block on write
                    Err(create_ssl_want_write_error(vm).upcast())
                }
                Err(crate::ssl::compat::SslError::Timeout(msg)) => {
                    Err(timeout_error_msg(vm, msg).upcast())
                }
                Err(crate::ssl::compat::SslError::Py(e)) => {
                    // Exception from a transport operation.
                    Err(zelf.remember_eof(e, vm))
                }
                Err(e) => {
                    // Other SSL errors
                    Err(zelf.remember_eof(e.into_py_err(vm), vm))
                }
            }
        }

        #[pymethod]
        fn pending(zelf: &Py<Self>) -> usize {
            // Returns the number of already decrypted bytes available for read
            // This is critical for asyncore's readable() method which checks socket.pending() > 0
            let mut conn_guard = zelf.connection.lock();
            let conn = match conn_guard.as_mut() {
                Some(c) => c,
                None => return 0, // No connection established yet
            };
            conn.pending_plaintext()
        }

        #[pymethod]
        fn write(zelf: &Py<Self>, b: ArgBytesLike, vm: &VirtualMachine) -> PyResult<usize> {
            if zelf.got_eof_error.load(Ordering::Relaxed) {
                return Err(create_ssl_eof_error(vm).upcast());
            }
            let data_bytes = b.borrow_buf();
            let data_len = data_bytes.len();

            if data_len == 0 {
                return Ok(0);
            }

            // Ensure handshake is done (SSL_write auto-completes handshake)
            if !zelf.handshake_completed() {
                Self::do_handshake(zelf, vm)?;
            }

            zelf.check_write_state(vm)?;

            // Call ssl_write (matches CPython's SSL_write_ex loop)
            let result = crate::ssl::compat::ssl_write(zelf, data_bytes.as_ref(), vm);

            match result {
                Ok(n) => {
                    zelf.check_deferred_cert_error(vm)?;
                    if let Some(exc) = zelf.take_msg_exc() {
                        return Err(exc);
                    }
                    Ok(n)
                }
                Err(crate::ssl::compat::SslError::WantRead) => {
                    Err(create_ssl_want_read_error(vm).upcast())
                }
                Err(crate::ssl::compat::SslError::WantWrite) => {
                    Err(create_ssl_want_write_error(vm).upcast())
                }
                Err(crate::ssl::compat::SslError::Timeout(msg)) => {
                    Err(timeout_error_msg(vm, msg).upcast())
                }
                Err(e) => Err(zelf.remember_eof(e.into_py_err(vm), vm)),
            }
        }

        #[pymethod]
        fn getpeercert(
            zelf: &Py<Self>,
            args: GetCertArgs,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyObjectRef>> {
            let binary = args.der.into_bool();

            // Check if handshake is complete
            if !zelf.handshake_completed() {
                return Err(vm.new_value_error("handshake not done yet"));
            }

            // Extract DER bytes from connection, releasing lock quickly
            let der_bytes = {
                let conn_guard = zelf.connection.lock();
                let conn = conn_guard
                    .as_ref()
                    .ok_or_else(|| vm.new_value_error("No TLS connection established"))?;

                let Some(peer_certificates) = conn.peer_certificates() else {
                    return Ok(None);
                };
                let cert = peer_certificates
                    .first()
                    .ok_or_else(|| vm.new_value_error("No peer certificate available"))?;
                cert.as_ref().to_vec()
            };

            if binary {
                // Return DER-encoded certificate as bytes
                return Ok(Some(vm.ctx.new_bytes(der_bytes).into()));
            }

            // Dictionary mode: check verify_mode
            let verify_mode = *zelf.context.read().verify_mode.read();

            if verify_mode == CERT_NONE {
                // Return empty dict when CERT_NONE
                return Ok(Some(vm.ctx.new_dict().into()));
            }

            cert::cert_der_to_dict_helper(vm, &der_bytes).map(Some)
        }

        #[pymethod]
        fn cipher(zelf: &Py<Self>) -> Option<(String, String, i32)> {
            // Extract cipher suite, releasing lock quickly
            let suite = {
                let conn_guard = zelf.connection.lock();
                conn_guard.as_ref()?.negotiated_cipher_suite()?
            };

            // Extract cipher information outside the lock
            let cipher = cipher::describe(&suite);

            // Note: returns a 3-tuple (name, protocol_version, bits)
            // The 'description' field is part of get_ciphers() output, not cipher()
            Some((
                cipher.name.to_owned(),
                cipher.protocol.to_owned(),
                cipher.bits.into(),
            ))
        }

        #[pymethod]
        fn group(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Option<String>> {
            let group = {
                let conn_guard = zelf.connection.lock();
                let Some(conn) = conn_guard.as_ref() else {
                    return Ok(None);
                };
                let Some(group) = conn.inner().negotiated_key_exchange_group() else {
                    return Ok(None);
                };
                group.name()
            };
            group
                .as_str()
                .map(|name| Some(name.to_owned()))
                .ok_or_else(|| {
                    vm.new_not_implemented_error(format!(
                        "The TLS provider has no name for negotiated group {:#06x}",
                        u16::from(group)
                    ))
                })
        }

        #[pymethod]
        fn client_sigalg(_zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Option<String>> {
            Err(vm.new_not_implemented_error(
                "Rustls does not expose the selected client authentication signature algorithm",
            ))
        }

        #[pymethod]
        fn server_sigalg(_zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Option<String>> {
            Err(vm.new_not_implemented_error(
                "Rustls does not expose the selected server handshake signature algorithm",
            ))
        }

        #[pymethod]
        fn uses_ktls_for_send(_zelf: &Py<Self>) -> bool {
            // This transport encrypts records in rustls; it never enables kernel TLS.
            false
        }

        #[pymethod]
        fn uses_ktls_for_recv(_zelf: &Py<Self>) -> bool {
            // This transport decrypts records in rustls; it never enables kernel TLS.
            false
        }

        #[pymethod]
        fn version(zelf: &Py<Self>) -> Option<String> {
            // Extract cipher suite, releasing lock quickly
            let suite = {
                let conn_guard = zelf.connection.lock();
                conn_guard.as_ref()?.negotiated_cipher_suite()?
            };

            // Convert to string outside the lock
            let version_str = match suite.version().version {
                rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2",
                rustls::ProtocolVersion::TLSv1_3 => "TLSv1.3",
                _ => "Unknown",
            };

            Some(version_str.to_string())
        }

        #[pymethod]
        fn selected_alpn_protocol(zelf: &Py<Self>) -> Option<String> {
            let conn_guard = zelf.connection.lock();
            let conn = conn_guard.as_ref()?;

            let alpn_bytes = conn.alpn_protocol()?;

            // Null byte protocol (vec![0u8]) means no actual ALPN match (fallback protocol)
            if alpn_bytes.is_empty() || alpn_bytes == [0u8] {
                return None;
            }

            // Convert bytes to string
            String::from_utf8(alpn_bytes.to_vec()).ok()
        }

        #[pymethod]
        fn selected_npn_protocol(_zelf: &Py<Self>) -> Option<String> {
            // NPN (Next Protocol Negotiation) is the predecessor to ALPN
            // It was deprecated in favor of ALPN (RFC 7301)
            // Rustls doesn't support NPN, only ALPN
            // Return None to indicate NPN is not supported
            None
        }

        #[pygetset]
        fn owner(zelf: &Py<Self>) -> Option<PyObjectRef> {
            zelf.owner.read().as_ref().and_then(|owner| owner.upgrade())
        }

        #[pygetset(setter)]
        fn set_owner(
            zelf: &Py<Self>,
            owner: PySetterValue<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let owner = owner
                .ok_or_else(|| vm.new_attribute_error("attribute 'owner' cannot be deleted"))?;
            *zelf.owner.write() = Some(owner.downgrade(None, vm)?);
            Ok(())
        }

        #[pygetset]
        fn server_side(zelf: &Py<Self>) -> bool {
            zelf.server_side
        }

        #[pygetset]
        fn context(zelf: &Py<Self>) -> PyRef<PySSLContext> {
            zelf.context.read().clone()
        }

        #[pygetset(setter)]
        fn set_context(
            zelf: &Py<Self>,
            value: PySetterValue<PyRef<PySSLContext>>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value
                .ok_or_else(|| vm.new_attribute_error("attribute 'context' cannot be deleted"))?;
            zelf.key_log.set_sink(value.key_log.clone());
            // Update context reference immediately
            // SSL_set_SSL_CTX allows context changes at any time,
            // even after handshake completion
            *zelf.context.write() = value;
            Ok(())
        }

        #[pygetset]
        fn server_hostname(zelf: &Py<Self>) -> Option<String> {
            zelf.server_hostname.read().clone()
        }

        #[pygetset(setter)]
        fn set_server_hostname(
            zelf: &Py<Self>,
            value: PySetterValue<Option<PyUtf8StrRef>>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value.ok_or_else(|| {
                vm.new_attribute_error("attribute 'server_hostname' cannot be deleted")
            })?;
            // Check if handshake is already done
            if zelf.handshake_completed() {
                return Err(
                    vm.new_value_error("Cannot set server_hostname on socket after handshake")
                );
            }

            // Validate hostname
            let hostname_string = value
                .map(|s| {
                    validate_hostname(s.as_str(), vm)?;
                    Ok::<String, _>(s.as_str().to_owned())
                })
                .transpose()?;

            *zelf.server_hostname.write() = hostname_string;
            Ok(())
        }

        #[pygetset]
        fn session(zelf: &Py<Self>, vm: &VirtualMachine) -> PyObjectRef {
            // Return the stored session object if any
            let sess = zelf.session.read().clone();
            sess.unwrap_or_else(|| vm.ctx.none())
        }

        #[pygetset(setter)]
        fn set_session(
            zelf: &Py<Self>,
            value: PySetterValue<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let value = value
                .ok_or_else(|| vm.new_attribute_error("attribute 'session' cannot be deleted"))?;
            let session = value
                .downcast_ref::<PySSLSession>()
                .ok_or_else(|| vm.new_type_error("Value is not a SSLSession."))?;

            if !Arc::ptr_eq(
                &session.context_identity,
                &zelf.context.read().context_identity,
            ) {
                return Err(vm.new_value_error("Session refers to a different SSLContext."));
            }

            // Check if this is a client socket
            if zelf.server_side {
                return Err(vm.new_value_error("Cannot set session for server-side SSLSocket"));
            }

            // Check if handshake is already done
            if zelf.handshake_completed() {
                return Err(vm.new_value_error("Cannot set session after handshake."));
            }

            // Store the session for potential use during handshake
            *zelf.session.write() = Some(value);

            Ok(())
        }

        #[pygetset]
        fn session_reused(zelf: &Py<Self>) -> bool {
            // Return the tracked session reuse status
            *zelf.session_was_reused.lock()
        }

        #[pymethod]
        fn compression(_zelf: &Py<Self>) -> Option<&'static str> {
            // rustls doesn't support compression
            None
        }

        #[pymethod]
        fn get_unverified_chain(
            zelf: &Py<Self>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyListRef>> {
            // Get peer certificates from the connection
            let conn_guard = zelf.connection.lock();
            let conn = conn_guard
                .as_ref()
                .ok_or_else(|| vm.new_value_error("Handshake not completed"))?;

            let certs = conn.peer_certificates();

            let Some(certs) = certs else {
                return Ok(None);
            };

            // Convert to list of Certificate objects
            let cert_list: Vec<PyObjectRef> = certs
                .iter()
                .map(|cert_der| {
                    let cert_bytes = cert_der.as_ref().to_vec();
                    PySSLCertificate {
                        der_bytes: cert_bytes,
                    }
                    .into_ref(&vm.ctx)
                    .into()
                })
                .collect();

            Ok(Some(vm.ctx.new_list(cert_list)))
        }

        #[pymethod]
        fn get_verified_chain(zelf: &Py<Self>, vm: &VirtualMachine) -> Option<PyListRef> {
            let chain_der = zelf.verified_chain.read().clone()?;

            // Convert DER chain to Python list of Certificate objects
            let cert_list: Vec<PyObjectRef> = chain_der
                .into_iter()
                .map(|der_bytes| PySSLCertificate { der_bytes }.into_ref(&vm.ctx).into())
                .collect();

            Some(vm.ctx.new_list(cert_list))
        }

        #[pymethod]
        fn shutdown(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            // A failed shutdown may still owe the peer a fatal alert. Resume
            // that output on unwrap retries before reporting the saved error.
            if matches!(*zelf.state.lock(), TlsState::SendingAlert { .. })
                && !zelf.pending_tls_output.lock().is_empty()
            {
                return zelf
                    .accept_client_hello(vm)
                    .map(|_| zelf.io.socket_object(vm));
            }
            if !zelf.handshake_completed() {
                return Err(SslError::create_ssl_error_with_reason(
                    vm,
                    Some("SSL"),
                    "SHUTDOWN_WHILE_IN_INIT",
                    "[SSL: SHUTDOWN_WHILE_IN_INIT] shutdown while in init",
                ));
            }
            if matches!(*zelf.state.lock(), TlsState::ShutDown) {
                return Ok(zelf.io.socket_object(vm));
            }

            let timeout = zelf.get_socket_timeout(vm)?;
            let deadline = timeout
                .filter(|timeout| !timeout.is_zero())
                .map(|timeout| std::time::Instant::now() + timeout);
            {
                let mut conn_guard = zelf.connection.lock();
                let conn = conn_guard
                    .as_mut()
                    .ok_or_else(|| vm.new_value_error("Connection not established"))?;

                if matches!(*zelf.state.lock(), TlsState::Connected) {
                    // rustls queues close_notify after previously buffered data.
                    // Record this before any fallible write so retries never queue
                    // another alert, even if the transport cannot accept output.
                    conn.send_close_notify();
                    *zelf.state.lock() = TlsState::ShuttingDown;
                }
            }

            let result = (|| loop {
                let bytes = {
                    let mut conn_guard = zelf.connection.lock();
                    let conn = conn_guard
                        .as_mut()
                        .ok_or_else(|| vm.new_value_error("Connection not established"))?;
                    conn.drain_tls()
                        .map_err(|e| SslError::from(e).into_py_err(vm))?
                };
                super::compat::send_all_bytes(zelf, bytes, vm, deadline)
                    .map_err(|e| e.into_py_err(vm))?;

                let io_state = {
                    let mut conn_guard = zelf.connection.lock();
                    let conn = conn_guard
                        .as_mut()
                        .ok_or_else(|| vm.new_value_error("Connection not established"))?;
                    conn.process_packets()
                        .map_err(|e| SslError::from(e).into_py_err(vm))?
                };
                if io_state.plaintext_bytes_to_read() != 0 {
                    return Err(SslError::create_ssl_error_with_reason(
                        vm,
                        Some("SSL"),
                        "APPLICATION_DATA_AFTER_CLOSE_NOTIFY",
                        "[SSL: APPLICATION_DATA_AFTER_CLOSE_NOTIFY] application data after close notify",
                    ));
                }
                if io_state.peer_has_closed() {
                    *zelf.state.lock() = TlsState::ShutDown;
                    return Ok(zelf.io.socket_object(vm));
                }

                let remaining = match deadline {
                    Some(deadline) => Some(
                        deadline
                            .checked_duration_since(std::time::Instant::now())
                            .ok_or_else(|| {
                                timeout_error_msg(vm, "The read operation timed out".to_owned())
                                    .upcast()
                            })?,
                    ),
                    None => timeout,
                };
                if zelf.sock_wait_for_io_with_timeout(SockWaitKind::Read, remaining, vm)? {
                    return Err(
                        timeout_error_msg(vm, "The read operation timed out".to_owned()).upcast(),
                    );
                }
                // Stop at each TLS record boundary, leaving an unencrypted
                // trailer after close_notify in the socket or incoming BIO.
                let data = super::compat::recv_at_most_one_tls_record(zelf, vm)
                    .map_err(|e| e.into_py_err(vm))?;
                let mut conn_guard = zelf.connection.lock();
                let conn = conn_guard
                    .as_mut()
                    .ok_or_else(|| vm.new_value_error("Connection not established"))?;
                super::compat::ssl_read_tls_records(conn, data, zelf.is_bio_mode(), vm)
                    .map_err(|e| e.into_py_err(vm))?;
            })();
            if let Err(error) = &result
                && error.fast_isinstance(PySSLError::class(&vm.ctx))
                && !error.fast_isinstance(PySSLWantReadError::class(&vm.ctx))
                && !error.fast_isinstance(PySSLWantWriteError::class(&vm.ctx))
            {
                // A protocol failure cannot resume as a normal shutdown. Keep
                // any fatal alert rustls queued and preserve the original error.
                let bytes = zelf
                    .connection
                    .lock()
                    .as_mut()
                    .and_then(|conn| conn.drain_tls().ok())
                    .unwrap_or_default();
                zelf.reject_connection(error.clone(), bytes, vm);
                return zelf
                    .accept_client_hello(vm)
                    .map(|_| zelf.io.socket_object(vm));
            }
            result
        }

        #[pymethod]
        fn shared_ciphers(zelf: &Py<Self>, vm: &VirtualMachine) -> Option<PyListRef> {
            // Return None for client-side sockets
            if !zelf.server_side {
                return None;
            }

            // Check if handshake completed
            if !zelf.handshake_completed() {
                return None;
            }

            // Get negotiated cipher suite from rustls
            let conn_guard = zelf.connection.lock();
            let conn = conn_guard.as_ref()?;

            let suite = conn.negotiated_cipher_suite()?;

            let cipher = cipher::describe(&suite);

            // Return as list with single tuple (name, version, bits)
            let tuple = vm.ctx.new_tuple(vec![
                vm.ctx.new_str(cipher.name).into(),
                vm.ctx.new_str(cipher.protocol).into(),
                vm.ctx.new_int(cipher.bits).into(),
            ]);
            Some(vm.ctx.new_list(vec![tuple.into()]))
        }

        #[pymethod]
        fn verify_client_post_handshake(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()> {
            // TLS 1.3 post-handshake authentication
            // This is only valid for server-side TLS 1.3 connections

            // Check if this is a server-side socket
            if !zelf.server_side {
                return Err(vm.new_value_error(
                    "Cannot perform post-handshake authentication on client-side socket",
                ));
            }

            // Check if handshake has been completed
            if !zelf.handshake_completed() {
                return Err(vm.new_value_error(
                    "Handshake must be completed before post-handshake authentication",
                ));
            }

            // Check connection exists and protocol version
            let conn_guard = zelf.connection.lock();
            if let Some(conn) = conn_guard.as_ref() {
                let version = match conn.inner() {
                    Connection::Client(_) => {
                        return Err(vm.new_value_error(
                            "Post-handshake authentication requires server socket",
                        ));
                    }
                    Connection::Server(server) => server.protocol_version(),
                };

                // Post-handshake auth is only available in TLS 1.3
                if version != Some(rustls::ProtocolVersion::TLSv1_3) {
                    // Get SSLError class from ssl module (not _ssl)
                    // ssl.py imports _ssl.SSLError as ssl.SSLError
                    let ssl_mod = vm.import("ssl", 0)?;
                    let ssl_error_class = ssl_mod.get_attr("SSLError", vm)?;

                    // Create SSLError instance with message containing WRONG_SSL_VERSION
                    let msg = "[SSL: WRONG_SSL_VERSION] wrong ssl version";
                    let args = vm.ctx.new_tuple(vec![vm.ctx.new_str(msg).into()]);
                    let exc = ssl_error_class.call((args,), vm)?;

                    return Err(exc
                        .downcast()
                        .map_err(|_| vm.new_type_error("Failed to create SSLError"))?);
                }
            } else {
                return Err(vm.new_value_error("No SSL connection established"));
            }

            // rustls doesn't provide an API for post-handshake authentication.
            // The rustls TLS library does not support requesting client certificates
            // after the initial handshake is completed.
            // Raise SSLError instead of NotImplementedError for compatibility
            Err(vm
                .new_os_subtype_error(
                    PySSLError::class(&vm.ctx).to_owned(),
                    None,
                    "Post-handshake authentication is not supported by the rustls backend. \
                 The rustls TLS library does not provide an API to request client certificates \
                 after the initial handshake. Consider requesting the client certificate \
                 during the initial handshake by setting the appropriate verify_mode before \
                 calling do_handshake().",
                )
                .upcast())
        }

        #[pymethod]
        fn get_channel_binding(
            zelf: &Py<Self>,
            args: ChannelBindingArgs,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyBytesRef>> {
            let cb_type_str = args.cb_type.as_str();
            if cb_type_str != "tls-unique" {
                return Err(super::msg::unknown_binding_type_error(cb_type_str, vm));
            }
            if !zelf.handshake_completed() {
                return Ok(None);
            }
            let master_secret = zelf.key_log.master_secret();
            let transcript = zelf.msg_state.lock().transcript().to_vec();
            let session_reused = *zelf.session_was_reused.lock();
            let suite = {
                let conn_guard = zelf.connection.lock();
                conn_guard
                    .as_ref()
                    .and_then(|conn| conn.negotiated_cipher_suite())
            };
            let Some(master_secret) = master_secret else {
                return Ok(None);
            };
            let Some(suite) = suite else {
                return Ok(None);
            };
            Ok(super::msg::tls12_unique(
                suite,
                &master_secret,
                &transcript,
                zelf.server_side,
                session_reused,
            )
            .map(|bytes| vm.ctx.new_bytes(bytes)))
        }
    }

    impl PySSLSocket {
        #[inline]
        fn repr_str(_zelf: &Py<Self>, _vm: &VirtualMachine) -> String {
            "<SSLSocket>".to_owned()
        }
    }

    impl Constructor for PySSLSocket {
        type Args = ();

        fn slot_new(_cls: PyTypeRef, _args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error(
                "Cannot directly instantiate SSLSocket, use SSLContext.wrap_socket()",
            ))
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            unimplemented!("use slot_new")
        }
    }

    // Clean up SSL socket resources on drop
    impl Drop for PySSLSocket {
        fn drop(&mut self) {
            // Only clear connection state.
            // Do NOT clear pending_tls_output - it may contain data that hasn't
            // been flushed to the socket yet. SSLSocket._real_close() in Python
            // doesn't call shutdown(), so when the socket is closed, pending TLS
            // data would be lost if we clear it here.
            // All fields (Vec, primitives) are automatically freed when the
            // struct is dropped, so explicit clearing is unnecessary.
            let _ = self.connection.lock().take();
        }
    }

    // MemoryBIO - provides in-memory buffer for SSL/TLS I/O
    #[pyattr]
    #[pyclass(name = "MemoryBIO", module = "_ssl")]
    #[derive(Debug, PyPayload)]
    struct PyMemoryBIO {
        inner: PyMutex<rustpython_host_env::ssl::MemoryBio>,
    }

    #[pyclass(with(Constructor), flags(BASETYPE))]
    impl PyMemoryBIO {
        #[pymethod]
        fn read(zelf: &Py<Self>, args: MemoryBioReadArgs, vm: &VirtualMachine) -> PyBytesRef {
            let mut bio = zelf.inner.lock();

            let read_len = if args.size >= 0 {
                args.size as usize
            } else {
                bio.pending()
            };

            vm.ctx.new_bytes(bio.read(read_len))
        }

        #[pymethod]
        fn write(zelf: &Py<Self>, b: PyObjectRef, vm: &VirtualMachine) -> PyResult<usize> {
            // Check if it's a memoryview and if it's contiguous
            if let Ok(mem_view) = b.get_attr("c_contiguous", vm) {
                // It's a memoryview, check if contiguous
                let is_contiguous: bool = mem_view.try_to_bool(vm)?;
                if !is_contiguous {
                    return Err(vm.new_buffer_error("non-contiguous buffer is not supported"));
                }
            }

            // Convert to bytes-like object
            let bytes_like = ArgBytesLike::try_from_object(vm, b)?;
            let data = bytes_like.borrow_buf();
            zelf.inner.lock().write(&data).map_err(|err| {
                vm.new_os_subtype_error(
                    PySSLError::class(&vm.ctx).to_owned(),
                    None,
                    err.to_string(),
                )
                .upcast()
            })
        }

        #[pymethod]
        fn write_eof(zelf: &Py<Self>, _vm: &VirtualMachine) {
            zelf.inner.lock().write_eof();
        }

        #[pygetset]
        fn pending(zelf: &Py<Self>) -> i32 {
            zelf.inner.lock().pending() as i32
        }

        #[pygetset]
        fn eof(zelf: &Py<Self>) -> bool {
            zelf.inner.lock().eof()
        }
    }

    impl Constructor for PyMemoryBIO {
        type Args = ();

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            Ok(Self {
                inner: PyMutex::new(rustpython_host_env::ssl::MemoryBio::new()),
            })
        }
    }

    // SSLSession - represents a cached SSL session
    // NOTE: This is an EMULATION - actual session data is managed by Rustls internally
    #[pyattr]
    #[pyclass(name = "SSLSession", module = "_ssl", unhashable = true)]
    #[derive(Debug, PyPayload)]
    struct PySSLSession {
        context_identity: Arc<()>,
        policy_identity: Arc<()>,
        client_config: Arc<rustls::ClientConfig>,
        chain_builder: Arc<VerifiedChainBuilder>,
        session_store: Arc<CapturingClientSessionStore>,
        server_name: Option<ServerName<'static>>,
        kind: ClientSessionKind,
        // Session ID - synthetic ID generated from metadata (NOT actual TLS session ID)
        session_id: Vec<u8>,
        // Session metadata
        creation_time: std::time::SystemTime,
        // Lifetime in seconds (default 7200 = 2 hours)
        lifetime: u64,
        has_ticket: bool,
    }

    #[pyclass(flags(BASETYPE), with(Comparable))]
    impl PySSLSession {
        #[pygetset]
        fn time(zelf: &Py<Self>) -> i64 {
            // Return session creation time as Unix timestamp
            zelf.creation_time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
        }

        #[pygetset]
        fn timeout(zelf: &Py<Self>) -> i64 {
            // Return session timeout/lifetime in seconds
            zelf.lifetime as i64
        }

        #[pygetset]
        fn ticket_lifetime_hint(zelf: &Py<Self>) -> i64 {
            // Return ticket lifetime hint (same as timeout for rustls)
            zelf.lifetime as i64
        }

        #[pygetset]
        fn id(zelf: &Py<Self>, vm: &VirtualMachine) -> PyBytesRef {
            vm.ctx.new_bytes(zelf.session_id.clone())
        }

        #[pygetset]
        fn has_ticket(zelf: &Py<Self>) -> bool {
            zelf.has_ticket
        }
    }

    impl Comparable for PySSLSession {
        fn cmp(
            zelf: &Py<Self>,
            other: &PyObject,
            op: PyComparisonOp,
            _vm: &VirtualMachine,
        ) -> PyResult<PyComparisonValue> {
            op.eq_only(|| {
                if let Some(other_session) = other.downcast_ref::<Self>() {
                    Ok((zelf.session_id == other_session.session_id).into())
                } else {
                    Ok(PyComparisonValue::NotImplemented)
                }
            })
        }
    }

    // Helper functions

    // OID module already imported at top of _ssl module

    #[derive(FromArgs)]
    struct ChannelBindingArgs {
        #[pyarg(any, default = "tls-unique")]
        cb_type: PyUtf8StrRef,
    }

    #[derive(FromArgs)]
    struct MemoryBioReadArgs {
        #[pyarg(positional, default = -1)]
        size: i32,
    }

    #[derive(FromArgs)]
    struct Txt2ObjArgs {
        txt: PyUtf8StrRef,
        #[pyarg(any, default)]
        name: bool,
    }

    #[pyfunction]
    fn txt2obj(args: Txt2ObjArgs, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let txt = args.txt.as_str();
        let name = args.name;

        // If name=False (default), only accept OID strings
        // If name=True, accept both names and OID strings
        let entry = if txt.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            // Looks like an OID string (starts with digit)
            oid::find_by_oid_string(txt)
        } else if name {
            // name=True: allow shortname/longname lookup
            oid::find_by_name(txt)
        } else {
            // name=False: only OID strings allowed, not names
            None
        };

        let entry = entry.ok_or_else(|| vm.new_value_error(format!("unknown object '{txt}'")))?;

        // Return tuple: (nid, shortname, longname, oid)
        Ok(vm
            .new_tuple((
                vm.ctx.new_int(entry.nid),
                vm.ctx.new_str(entry.short_name),
                vm.ctx.new_str(entry.long_name),
                // OpenSSL names some objects without giving them an OID, and
                // `nid2obj` reports the fourth field as None for those.
                entry
                    .oid_string()
                    .map_or_else(|| vm.ctx.none(), |oid| vm.ctx.new_str(oid).into()),
            ))
            .into())
    }

    #[pyfunction]
    fn nid2obj(nid: i32, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let entry = oid::find_by_nid(nid)
            .ok_or_else(|| vm.new_value_error(format!("unknown NID {nid}")))?;

        // Return tuple: (nid, shortname, longname, oid)
        Ok(vm
            .new_tuple((
                vm.ctx.new_int(entry.nid),
                vm.ctx.new_str(entry.short_name),
                vm.ctx.new_str(entry.long_name),
                // OpenSSL names some objects without giving them an OID, and
                // `nid2obj` reports the fourth field as None for those.
                entry
                    .oid_string()
                    .map_or_else(|| vm.ctx.none(), |oid| vm.ctx.new_str(oid).into()),
            ))
            .into())
    }

    #[pyfunction]
    fn get_default_verify_paths(vm: &VirtualMachine) -> PyObjectRef {
        // Lib/ssl.py expects: (openssl_cafile_env, openssl_cafile, openssl_capath_env, openssl_capath)
        let (default_cafile, default_capath) =
            rustpython_host_env::native_certs::default_verify_paths();

        let tuple = vm.ctx.new_tuple(vec![
            vm.ctx.new_str("SSL_CERT_FILE").into(), // openssl_cafile_env
            vm.ctx.new_str(default_cafile).into(),  // openssl_cafile
            vm.ctx.new_str("SSL_CERT_DIR").into(),  // openssl_capath_env
            vm.ctx.new_str(default_capath).into(),  // openssl_capath
        ]);

        tuple.into()
    }

    #[pyfunction]
    fn get_sigalgs(vm: &VirtualMachine) -> PyResult<PyListRef> {
        // These are the TLS schemes advertised by the installed provider, in its
        // preference order, rather than certificate signature algorithms.
        let names = CryptoExt::get_provider()
            .signature_verification_algorithms
            .supported_schemes()
            .into_iter()
            .map(|scheme| {
                let name =
                    rustpython_host_env::ssl::sigalg::scheme_name(scheme).ok_or_else(|| {
                        vm.new_not_implemented_error(format!(
                            "The TLS provider uses an unrecognized signature scheme {:#06x}",
                            u16::from(scheme)
                        ))
                    })?;
                Ok(vm.ctx.new_str(name).into())
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(vm.ctx.new_list(names))
    }

    #[pyfunction]
    fn RAND_status() -> i32 {
        1 // The configured rustls provider supplies cryptographic randomness.
    }

    #[pyfunction]
    fn RAND_add(_string: ArgStrOrBytesLike, _entropy: ArgIntoFloat) {
        // No-op: the configured rustls provider handles its own entropy.
    }

    #[pyfunction]
    fn RAND_bytes(n: i32, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        // Validate n is not negative
        if n < 0 {
            return Err(vm.new_value_error("num must be positive"));
        }

        let mut buf = vm.new_zeroed_bytes(n as usize)?;
        CryptoExt::get_provider()
            .secure_random
            .fill(&mut buf)
            .map_err(|_| vm.new_os_error("Failed to generate random bytes"))?;
        Ok(PyBytesRef::from(vm.ctx.new_bytes(buf)))
    }

    #[pyfunction]
    fn RAND_pseudo_bytes(n: i32, vm: &VirtualMachine) -> PyResult<(PyBytesRef, bool)> {
        // Rustls providers expose cryptographically strong random bytes.
        let bytes = RAND_bytes(n, vm)?;
        Ok((bytes, true))
    }

    // Test helper to decode a certificate from a file path
    //
    // This is a simplified wrapper around cert_der_to_dict_helper that handles
    // file reading and PEM/DER auto-detection. Used by test suite.
    #[pyfunction]
    fn _test_decode_cert(path: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        // Read certificate file
        let path_str = path.as_str();
        let cert_data = rustpython_host_env::fs::read(path_str).map_err(|e| {
            vm.new_os_error(format!("Failed to read certificate file {path_str}: {e}"))
        })?;

        // Auto-detect PEM vs DER format
        let cert_der = if cert_data
            .windows(27)
            .any(|w| w == b"-----BEGIN CERTIFICATE-----")
        {
            // Parse PEM format
            let mut cursor = std::io::Cursor::new(&cert_data);
            rustls_pemfile::certs(&mut cursor)
                .find_map(|r| r.ok())
                .ok_or_else(|| vm.new_value_error("No valid certificate found in PEM file"))?
                .to_vec()
        } else {
            // Assume DER format
            cert_data
        };

        // Reuse the comprehensive helper function
        cert::cert_der_to_dict_helper(vm, &cert_der)
    }

    #[pyfunction]
    fn DER_cert_to_PEM_cert(der_cert: ArgBytesLike, vm: &VirtualMachine) -> PyResult<PyStrRef> {
        let der_bytes = der_cert.borrow_buf();
        let bytes_slice: &[u8] = der_bytes.as_ref();

        // Use pem-rfc7468 for RFC 7468 compliant PEM encoding
        let pem_str = encode_string("CERTIFICATE", LineEnding::LF, bytes_slice)
            .map_err(|e| vm.new_value_error(format!("PEM encoding failed: {e}")))?;

        Ok(vm.ctx.new_str(pem_str))
    }

    #[pyfunction]
    fn PEM_cert_to_DER_cert(pem_cert: PyUtf8StrRef, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        // Parse PEM format
        let mut cursor = std::io::Cursor::new(pem_cert.as_bytes());
        let mut certs = rustls_pemfile::certs(&mut cursor);

        if let Some(Ok(cert)) = certs.next() {
            Ok(vm.ctx.new_bytes(cert.to_vec()))
        } else {
            Err(vm.new_value_error("Failed to parse PEM certificate"))
        }
    }

    // Windows-specific certificate store enumeration functions
    #[cfg(windows)]
    #[derive(FromArgs)]
    struct CertificateStoreArgs {
        #[pyarg(any)]
        store_name: PyObjectRef,
    }

    #[cfg(windows)]
    impl CertificateStoreArgs {
        fn validated_name(self, function: &str, vm: &VirtualMachine) -> PyResult<PyUtf8StrRef> {
            // Keep conversion after the complete argument-shape check, including
            // unexpected keywords, and before any certificate store is opened.
            if self
                .store_name
                .downcast_ref::<crate::vm::builtins::PyStr>()
                .is_none()
            {
                let actual = if vm.is_none(&self.store_name) {
                    "None".to_owned()
                } else {
                    let name = self.store_name.class().name();
                    name[..name.floor_char_boundary(name.len().min(50))].to_owned()
                };
                return Err(vm.new_type_error(format!(
                    "{function}() argument 'store_name' must be str, not {actual}"
                )));
            }
            let name = PyUtf8StrRef::try_from_object(vm, self.store_name)?;
            if name.as_str().contains('\0') {
                return Err(vm.new_value_error("embedded null character"));
            }
            Ok(name)
        }
    }

    #[cfg(windows)]
    #[pyfunction]
    fn enum_certificates(
        args: CertificateStoreArgs,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<PyObjectRef>> {
        let store_name = args.validated_name("enum_certificates", vm)?;
        let store_name_str = store_name.as_str();
        let certs = rustpython_host_env::cert_store::enum_certificates(store_name_str);
        if !certs.had_open_store {
            return Err(vm.new_os_error(format!(
                "failed to open certificate store {store_name_str:?}"
            )));
        }

        let certs = certs.entries.into_iter().map(|c| {
            let cert = vm.ctx.new_bytes(c.der);
            let enc_type = match c.encoding {
                rustpython_host_env::cert_store::EncodingType::X509Asn => vm.new_pyobj("x509_asn"),
                rustpython_host_env::cert_store::EncodingType::Pkcs7Asn => {
                    vm.new_pyobj("pkcs_7_asn")
                }
                rustpython_host_env::cert_store::EncodingType::Other(other) => vm.new_pyobj(other),
            };
            let usage: PyObjectRef = match c.valid_uses {
                Ok(rustpython_host_env::cert_store::CertificateUses::All) => {
                    vm.ctx.new_bool(true).into()
                }
                Ok(rustpython_host_env::cert_store::CertificateUses::Oids(oids)) => {
                    match crate::builtins::PyFrozenSet::from_iter(
                        vm,
                        oids.into_iter().map(|oid| vm.ctx.new_str(oid).into()),
                    ) {
                        Ok(set) => set.into_ref(&vm.ctx).into(),
                        Err(_) => vm.ctx.new_bool(true).into(),
                    }
                }
                Err(_) => vm.ctx.new_bool(true).into(),
            };
            Ok(vm.new_tuple((cert, enc_type, usage)).into())
        });
        certs.collect::<PyResult<Vec<_>>>()
    }

    #[cfg(windows)]
    #[pyfunction]
    fn enum_crls(args: CertificateStoreArgs, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        let store_name = args.validated_name("enum_crls", vm)?;
        let store_name_str = store_name.as_str();
        let crls = rustpython_host_env::cert_store::enum_crls(store_name_str).map_err(|_| {
            vm.new_os_error(format!(
                "failed to open certificate store {store_name_str:?}"
            ))
        })?;

        Ok(crls
            .into_iter()
            .map(|crl| {
                let enc_type = match crl.encoding {
                    rustpython_host_env::cert_store::EncodingType::X509Asn => {
                        vm.new_pyobj("x509_asn")
                    }
                    rustpython_host_env::cert_store::EncodingType::Pkcs7Asn => {
                        vm.new_pyobj("pkcs_7_asn")
                    }
                    rustpython_host_env::cert_store::EncodingType::Other(other) => {
                        vm.new_pyobj(other)
                    }
                };
                vm.new_tuple((vm.ctx.new_bytes(crl.der), enc_type)).into()
            })
            .collect())
    }

    // Certificate type for SSL module (pure Rust implementation)
    #[pyattr]
    #[pyclass(module = "_ssl", name = "Certificate")]
    #[derive(Debug, PyPayload)]
    pub(super) struct PySSLCertificate {
        // Store the raw DER bytes
        der_bytes: Vec<u8>,
    }

    impl PySSLCertificate {
        fn parse(&self) -> Result<x509_parser::certificate::X509Certificate<'_>, String> {
            match x509_parser::parse_x509_certificate(&self.der_bytes) {
                Ok((_, cert)) => Ok(cert),
                Err(e) => Err(format!("Failed to parse certificate: {e}")),
            }
        }
    }

    #[derive(FromArgs)]
    struct CertificatePublicBytesArgs {
        #[pyarg(any, default = ENCODING_PEM, py_default = "Encoding.PEM")]
        format: i32,
    }

    #[pyclass(flags(IMMUTABLETYPE, DISALLOW_INSTANTIATION), with(Comparable))]
    impl PySSLCertificate {
        #[pymethod]
        fn __hash__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> PyResult<PyHash> {
            let zelf = zelf
                .downcast_ref::<Self>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __hash__"))?;
            let mut hasher = DefaultHasher::new();
            zelf.der_bytes.hash(&mut hasher);
            Ok(hasher.finish() as PyHash)
        }

        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<Self>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(Self::repr_str(zelf, vm)))
        }

        #[pymethod]
        fn public_bytes(
            zelf: &Py<Self>,
            args: CertificatePublicBytesArgs,
            vm: &VirtualMachine,
        ) -> PyResult<PyObjectRef> {
            let format = args.format;

            match format {
                x if x == ENCODING_DER => {
                    // Return DER bytes directly
                    Ok(vm.ctx.new_bytes(zelf.der_bytes.clone()).into())
                }
                x if x == ENCODING_PEM => {
                    // Convert DER to PEM using RFC 7468 compliant encoding
                    let pem_str = encode_string("CERTIFICATE", LineEnding::LF, &zelf.der_bytes)
                        .map_err(|e| vm.new_value_error(format!("PEM encoding failed: {e}")))?;
                    Ok(vm.ctx.new_str(pem_str).into())
                }
                _ => Err(vm.new_value_error("Unsupported format")),
            }
        }

        #[pymethod]
        fn get_info(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            cert::cert_der_to_dict_helper(vm, &zelf.der_bytes)
        }
    }

    // Implement Comparable trait for PySSLCertificate
    impl Comparable for PySSLCertificate {
        fn cmp(
            zelf: &Py<Self>,
            other: &PyObject,
            op: PyComparisonOp,
            _vm: &VirtualMachine,
        ) -> PyResult<PyComparisonValue> {
            op.eq_only(|| {
                if let Some(other_cert) = other.downcast_ref::<Self>() {
                    Ok((zelf.der_bytes == other_cert.der_bytes).into())
                } else {
                    Ok(PyComparisonValue::NotImplemented)
                }
            })
        }
    }

    impl PySSLCertificate {
        #[inline]
        fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> String {
            // Try to parse and show subject
            match zelf.parse() {
                Ok(cert) => {
                    let subject = cert.subject();
                    // Get CN if available
                    let cn = subject
                        .iter_common_name()
                        .next()
                        .and_then(|attr| attr.as_str().ok())
                        .unwrap_or("Unknown");
                    format!("<Certificate(subject=CN={cn})>")
                }
                Err(_) => "<Certificate(invalid)>".to_owned(),
            }
        }
    }
}
