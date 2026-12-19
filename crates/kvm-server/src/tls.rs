//! TLS transport built on rustls and axum-server.
use crate::transport::WriteTimeoutAcceptor;
use axum::{Router, http::Uri};
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use std::{future::Future, io, net::TcpListener, path::PathBuf, time::Duration};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct TlsSettings {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub origin: String,
}

impl TlsSettings {
    pub fn from_env() -> Result<Option<Self>, Error> {
        Self::validate_config(
            std::env::var_os("OHMYKVM_TLS_CERT").map(PathBuf::from),
            std::env::var_os("OHMYKVM_TLS_KEY").map(PathBuf::from),
            std::env::var("OHMYKVM_PUBLIC_ORIGIN").ok(),
        )
    }

    fn validate_config(
        certificate: Option<PathBuf>,
        private_key: Option<PathBuf>,
        origin: Option<String>,
    ) -> Result<Option<Self>, Error> {
        if certificate.is_none() && private_key.is_none() && origin.is_none() {
            return Ok(None);
        }
        let (Some(certificate), Some(private_key), Some(origin)) =
            (certificate, private_key, origin)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS certificate, key and public origin must be configured together",
            )
            .into());
        };
        let uri: Uri = origin.parse()?;
        let authority = uri.authority().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "TLS origin requires a host")
        })?;
        if certificate.as_os_str().is_empty()
            || private_key.as_os_str().is_empty()
            || uri.scheme_str() != Some("https")
            || authority.as_str().contains('@')
            || authority.host().is_empty()
            || authority
                .as_str()
                .strip_prefix(authority.host())
                .is_none_or(|suffix| {
                    !suffix.is_empty()
                        && suffix
                            .strip_prefix(':')
                            .and_then(|port| port.parse::<u16>().ok())
                            .is_none_or(|port| port == 0)
                })
            || origin != format!("https://{authority}")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "public origin must be exactly https://host[:port]",
            )
            .into());
        }
        Ok(Some(Self {
            certificate,
            private_key,
            origin,
        }))
    }
}

pub async fn serve(
    listener: TcpListener,
    app: Router,
    settings: TlsSettings,
    write_timeout: Duration,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), Error> {
    // Select the established AWS-LC provider explicitly, including builds that
    // link additional rustls consumers.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = RustlsConfig::from_pem_file(settings.certificate, settings.private_key).await?;
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    let task = tokio::spawn(async move {
        shutdown.await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(5)));
    });
    let acceptor = RustlsAcceptor::new(config).acceptor(WriteTimeoutAcceptor(write_timeout));
    let result = axum_server::from_tcp(listener)?
        .acceptor(acceptor)
        .handle(handle)
        .serve(app.into_make_service())
        .await;
    task.abort();
    result?;
    Ok(())
}

pub async fn serve_http(
    listener: TcpListener,
    app: Router,
    write_timeout: Duration,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), Error> {
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    let task = tokio::spawn(async move {
        shutdown.await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(5)));
    });
    let result = axum_server::from_tcp(listener)?
        .acceptor(WriteTimeoutAcceptor(write_timeout))
        .handle(handle)
        .serve(app.into_make_service())
        .await;
    task.abort();
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_requires_complete_configuration_and_an_exact_https_origin() {
        assert!(
            TlsSettings::validate_config(None, None, None)
                .unwrap()
                .is_none()
        );
        assert!(TlsSettings::validate_config(Some("cert.pem".into()), None, None).is_err());
        for origin in [
            "http://localhost",
            "https://user@localhost",
            "https://localhost/",
            "https://localhost/a",
            "https://localhost?q=a",
            "https://localhost#frag",
            "https://localhost:0",
            "https://localhost:99999",
            "https://",
        ] {
            assert!(
                TlsSettings::validate_config(
                    Some("cert.pem".into()),
                    Some("key.pem".into()),
                    Some(origin.into())
                )
                .is_err(),
                "{origin}"
            );
        }
        for origin in [
            "https://localhost",
            "https://kvm.example.test:8787",
            "https://[::1]:8787",
        ] {
            assert!(
                TlsSettings::validate_config(
                    Some("cert.pem".into()),
                    Some("key.pem".into()),
                    Some(origin.into())
                )
                .unwrap()
                .is_some()
            );
        }
    }
}
