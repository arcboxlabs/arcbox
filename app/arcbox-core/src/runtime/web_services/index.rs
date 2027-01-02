//! Publishes the built-in index only from a validated snapshot of the current physical VM.

use arcbox_connect::v1::ListGuestWebServicesRequest;
use arcbox_dns::{NamePattern, claims::Claim};
use arcbox_engine::vm::VmIncarnation;

use super::*;

impl Runtime {
    /// Refreshes the index address from a dedicated guest directory request.
    /// The caller must cancel through the token and await completion.
    ///
    /// # Errors
    /// Returns an error for an unavailable VM, cancelled request, or invalid guest endpoint.
    pub async fn refresh_web_index(&self, cancelled: &CancellationToken) -> Result<()> {
        let _ = self.refresh_web_index_keepalive(None, cancelled).await?;
        Ok(())
    }

    /// Refreshes the index address over a reusable `(VmIncarnation, AgentClient)`
    /// connection (`P-05`), returning the admitted client and whether the
    /// validated built-in apex route is currently published (`settled`).
    ///
    /// Reuses `cached` only when its [`VmIncarnation`] matches the current
    /// physical System VM run; otherwise opens a fresh connection for that run.
    ///
    /// # Errors
    /// Returns an error for an unavailable VM, cancelled request, or invalid guest endpoint.
    pub async fn refresh_web_index_keepalive(
        &self,
        cached: Option<(VmIncarnation, arcbox_engine::agent_client::AgentClient)>,
        cancelled: &CancellationToken,
    ) -> Result<(
        VmIncarnation,
        arcbox_engine::agent_client::AgentClient,
        bool,
    )> {
        let expected = self.container_network_incarnation()?;
        let agent = match cached {
            Some((incarnation, agent)) if incarnation == expected => agent,
            _ => self.connect_system_agent_expected(expected.clone()).await?,
        };
        let (agent, response) = agent
            .list_guest_web_services_keepalive(
                ListGuestWebServicesRequest {
                    hostname: self.config.network.dns_domain.to_string(),
                    ..Default::default()
                },
                cancelled,
            )
            .await?;
        let settled = self
            .apply_web_index(&expected, response.services, cancelled)
            .await?;
        Ok((expected, agent, settled))
    }

    async fn apply_web_index(
        &self,
        expected: &VmIncarnation,
        services: Vec<GuestWebService>,
        cancelled: &CancellationToken,
    ) -> Result<bool> {
        let apex = &self.config.network.dns_domain;
        let gateway = self.config.container.cidr.docker_bridge_gateway();
        let address = match services.as_slice() {
            [] => None,
            [
                GuestWebService {
                    route: Some(Route::Index(route)),
                    ..
                },
            ] if route.hostname == apex.as_str() && route.ipv4_address == gateway.to_string() => {
                Some(gateway.into())
            }
            _ => {
                return Err(CoreError::Vm(
                    "guest index does not match the configured apex and gateway".into(),
                ));
            }
        };
        let settled = address.is_some();
        let mut state = self.host_network.commit.lock().await;
        if cancelled.is_cancelled() {
            return Err(CoreError::Vm("index publication cancelled".into()));
        }
        self.with_host_network_incarnation(self.default_machine_name(), expected, || ())?;
        self.prepare_container_incarnation(&mut state, expected)
            .await?;
        self.with_host_network_incarnation(self.default_machine_name(), expected, || {
            if cancelled.is_cancelled() {
                return Err(CoreError::Vm("index publication cancelled".into()));
            }
            self.replace_dns_registration(
                "system:index",
                vec![Claim::exclusive(
                    NamePattern::Exact(apex.clone()),
                    "system:index".into(),
                    "index".into(),
                )],
                address,
            );
            Ok(settled)
        })?
    }

    /// Withdraws the index address while preserving its permanent apex reservation.
    pub async fn withdraw_web_index(&self) {
        let _state = self.host_network.commit.lock().await;
        self.remove_dns_registration("system:index");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::NetworkFixture;

    fn endpoint(runtime: &Runtime) -> Vec<GuestWebService> {
        vec![GuestWebService {
            route: IndexWebService {
                hostname: runtime.config.network.dns_domain.to_string(),
                ipv4_address: runtime
                    .config
                    .container
                    .cidr
                    .docker_bridge_gateway()
                    .to_string(),
                managed_https: true,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }]
    }

    #[tokio::test]
    async fn publication_requires_the_captured_vm_and_retires_with_that_vm() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = NetworkFixture::default();
        let runtime = Runtime::new(crate::Config {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        })
        .unwrap()
        .with_network_fixture(fixture.clone());
        let expected = runtime.container_network_incarnation().unwrap();
        let cancelled = CancellationToken::new();
        runtime
            .apply_web_index(&expected, endpoint(&runtime), &cancelled)
            .await
            .unwrap();
        let revision = runtime
            .dns_registry
            .read()
            .unwrap()
            .get("system:index")
            .unwrap()
            .revision;
        let snapshot = runtime.capture_container_snapshot().await.unwrap().unwrap();
        runtime
            .apply_web_index(&expected, endpoint(&runtime), &cancelled)
            .await
            .unwrap();
        assert_eq!(
            runtime
                .dns_registry
                .read()
                .unwrap()
                .get("system:index")
                .unwrap()
                .revision,
            revision
        );
        assert!(snapshot.commit(&[]).await.unwrap().is_committed());
        fixture.restart();
        assert!(
            runtime
                .apply_web_index(&expected, endpoint(&runtime), &cancelled)
                .await
                .is_err()
        );
        runtime
            .retire_system_vm_container_networking()
            .await
            .unwrap();
        assert!(
            runtime
                .dns_registry
                .read()
                .unwrap()
                .get("system:index")
                .is_none()
        );
        assert!(matches!(
            runtime
                .dns_registry
                .read()
                .unwrap()
                .resolve(&runtime.config.network.dns_domain),
            Lookup::Reserved(_)
        ));
        let current = runtime.container_network_incarnation().unwrap();
        runtime
            .apply_web_index(&current, endpoint(&runtime), &cancelled)
            .await
            .unwrap();
        let snapshot = runtime.capture_container_snapshot().await.unwrap().unwrap();
        runtime.withdraw_web_index().await;
        assert!(snapshot.commit(&[]).await.unwrap().is_committed());
        assert!(
            runtime
                .dns_registry
                .read()
                .unwrap()
                .get("system:index")
                .is_none()
        );
        runtime.close_host_network_admission();
        assert!(
            runtime
                .apply_web_index(&current, endpoint(&runtime), &cancelled)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn invalid_cancelled_and_missing_routes_never_publish_an_address() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = Runtime::new(crate::Config {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        })
        .unwrap()
        .with_network_fixture(NetworkFixture::default());
        let expected = runtime.container_network_incarnation().unwrap();
        let cancelled = CancellationToken::new();
        let mut wrong_apex = endpoint(&runtime);
        let Some(Route::Index(route)) = &mut wrong_apex[0].route else {
            panic!("index fixture")
        };
        route.hostname = "other.local".into();
        let mut wrong_gateway = endpoint(&runtime);
        let Some(Route::Index(route)) = &mut wrong_gateway[0].route else {
            panic!("index fixture")
        };
        route.ipv4_address = "172.17.0.2".into();
        for routes in [
            wrong_apex,
            wrong_gateway,
            [endpoint(&runtime), endpoint(&runtime)].concat(),
            vec![GuestWebService::default()],
            vec![GuestWebService {
                route: arcbox_connect::v1::MachineWebService {
                    machine_name: "default".into(),
                    hostname: runtime.config.network.dns_domain.to_string(),
                    ipv4_address: runtime
                        .config
                        .container
                        .cidr
                        .docker_bridge_gateway()
                        .to_string(),
                    http_port: 80,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }],
        ] {
            assert!(
                runtime
                    .apply_web_index(&expected, routes, &cancelled)
                    .await
                    .is_err()
            );
            assert!(
                runtime
                    .dns_registry
                    .read()
                    .unwrap()
                    .get("system:index")
                    .is_none()
            );
        }
        runtime
            .apply_web_index(&expected, endpoint(&runtime), &cancelled)
            .await
            .unwrap();
        runtime
            .apply_web_index(&expected, Vec::new(), &cancelled)
            .await
            .unwrap();
        assert_eq!(
            runtime
                .dns_registry
                .read()
                .unwrap()
                .get("system:index")
                .unwrap()
                .address,
            None
        );
        cancelled.cancel();
        assert!(
            runtime
                .apply_web_index(&expected, endpoint(&runtime), &cancelled)
                .await
                .is_err()
        );
        assert_eq!(
            runtime
                .dns_registry
                .read()
                .unwrap()
                .get("system:index")
                .unwrap()
                .address,
            None
        );
    }

    #[tokio::test]
    async fn keepalive_refresh_reuses_one_agent_connection_and_drops_on_vm_restart() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::IntoRawFd as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        use arcbox_connect::v1::{AgentPingResponse, ListGuestWebServicesResponse};
        use arcbox_constants::wire::{AGENT_PROTOCOL_VERSION, MessageType};
        use arcbox_engine::agent_client::AgentClient;
        use buffa::Message as _;

        fn recv_frame(peer: &mut UnixStream, expected: MessageType) -> Vec<u8> {
            let mut len = [0u8; 4];
            peer.read_exact(&mut len).unwrap();
            let mut frame = vec![0u8; u32::from_be_bytes(len) as usize];
            peer.read_exact(&mut frame).unwrap();
            assert_eq!(
                u32::from_be_bytes(frame[..4].try_into().unwrap()),
                expected as u32
            );
            let trace_len = u16::from_be_bytes(frame[4..6].try_into().unwrap()) as usize;
            frame[6 + trace_len..].to_vec()
        }

        let directory = tempfile::tempdir().unwrap();
        let fixture = NetworkFixture::default();
        let runtime = Runtime::new(crate::Config {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        })
        .unwrap()
        .with_network_fixture(fixture.clone());
        let expected = runtime.container_network_incarnation().unwrap();
        let routes = endpoint(&runtime);

        let (host, mut guest) = UnixStream::pair().unwrap();
        guest
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let peer = std::thread::spawn(move || {
            // Exactly ONE Ping handshake across three consecutive keepalive refreshes.
            let _ = recv_frame(&mut guest, MessageType::PingRequest);
            guest
                .write_all(&AgentClient::build_message(
                    MessageType::PingResponse,
                    "",
                    &AgentPingResponse {
                        protocol_version: AGENT_PROTOCOL_VERSION,
                        ..Default::default()
                    }
                    .encode_to_vec(),
                ))
                .unwrap();

            for reply in [Vec::new(), routes.clone(), routes] {
                let payload = recv_frame(&mut guest, MessageType::ListGuestWebServicesRequest);
                let req = ListGuestWebServicesRequest::decode_from_slice(&payload).unwrap();
                assert_eq!(req.hostname, "arcbox.local");
                guest
                    .write_all(&AgentClient::build_message(
                        MessageType::ListGuestWebServicesResponse,
                        "",
                        &ListGuestWebServicesResponse {
                            services: reply,
                            ..Default::default()
                        }
                        .encode_to_vec(),
                    ))
                    .unwrap();
            }
            // When the VM incarnation restarts, the stale connection is dropped cleanly (EOF).
            assert_eq!(guest.read(&mut [0u8; 1]).unwrap(), 0);
        });

        let client = AgentClient::from_fd_async(3, host.into_raw_fd()).unwrap();
        let cancelled = CancellationToken::new();

        let (inc1, client, settled1) = runtime
            .refresh_web_index_keepalive(Some((expected.clone(), client)), &cancelled)
            .await
            .unwrap();
        assert_eq!(inc1, expected);
        assert!(!settled1);

        let (inc2, client, settled2) = runtime
            .refresh_web_index_keepalive(Some((inc1, client)), &cancelled)
            .await
            .unwrap();
        assert_eq!(inc2, expected);
        assert!(settled2);

        let (inc3, client, settled3) = runtime
            .refresh_web_index_keepalive(Some((inc2, client)), &cancelled)
            .await
            .unwrap();
        assert_eq!(inc3, expected);
        assert!(settled3);

        // Restarting the VM invalidates `inc3`, dropping the cached socket before reconnecting.
        fixture.restart();
        assert!(
            runtime
                .refresh_web_index_keepalive(Some((inc3, client)), &cancelled)
                .await
                .is_err()
        );
        peer.join().unwrap();
    }
}
