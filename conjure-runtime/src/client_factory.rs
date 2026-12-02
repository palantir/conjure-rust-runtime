// Copyright 2020 Palantir Technologies, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//! The client factory.
#[cfg(not(target_arch = "wasm32"))]
use crate::blocking;
use crate::builder::{CachedConfig, UncachedConfig};
use crate::config::{ServiceConfig, ServicesConfig};
use crate::weak_cache::{Cached, WeakCache};
use crate::{Builder, ClientState, Host, PerHostClients};
use crate::{
    Client, ClientQos, ErrorParameterFormat, HostMetricsRegistry, Idempotency,
    NodeSelectionStrategy, ServerQos, ServiceError, UserAgent,
};
use arc_swap::ArcSwap;
use conjure_error::Error;
#[cfg(not(target_arch = "wasm32"))]
use conjure_http::client::Service;
use conjure_http::client::{AsyncService, ConjureRuntime};
use conjure_runtime_config::service_config;
use refreshable::{RefreshHandle, Refreshable};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use tokio::runtime::Handle;
use witchcraft_log::warn;
use witchcraft_metrics::MetricRegistry;

const STATE_CACHE_CAPACITY: usize = 10_000;

/// A factory type which can create clients that will live-reload in response to configuration updates.
#[derive(Clone)]
pub struct ClientFactory<T = Complete>(T);

/// The config builder stage.
pub struct ConfigStage(());

/// The user agent builder stage.
pub struct UserAgentStage {
    config: Arc<Refreshable<ServicesConfig, Error>>,
}

#[derive(Clone)]
struct CacheManager {
    uncached_inner: UncachedConfig,
    cache: WeakCache<CachedConfig, ClientState>,
}

impl CacheManager {
    fn uncached(&self) -> &UncachedConfig {
        &self.uncached_inner
    }

    fn uncached_mut(&mut self) -> &mut UncachedConfig {
        self.cache = WeakCache::new(STATE_CACHE_CAPACITY);
        &mut self.uncached_inner
    }
}

/// The complete builder stage.
#[derive(Clone)]
pub struct Complete {
    config: Arc<Refreshable<ServicesConfig, Error>>,
    user_agent: UserAgent,
    client_qos: ClientQos,
    server_qos: ServerQos,
    service_error: ServiceError,
    idempotency: Idempotency,
    node_selection_strategy: NodeSelectionStrategy,
    error_parameter_format: ErrorParameterFormat,
    cache_manager: CacheManager,
}

impl Default for ClientFactory<ConfigStage> {
    #[inline]
    fn default() -> Self {
        ClientFactory::builder()
    }
}

impl ClientFactory<ConfigStage> {
    /// Creates a new builder to construct a client factory.
    #[inline]
    pub fn builder() -> Self {
        ClientFactory(ConfigStage(()))
    }

    /// Sets the refreshable configuration used for service clients.
    #[inline]
    pub fn config(
        self,
        config: Refreshable<ServicesConfig, Error>,
    ) -> ClientFactory<UserAgentStage> {
        ClientFactory(UserAgentStage {
            config: Arc::new(config),
        })
    }
}

impl ClientFactory<UserAgentStage> {
    /// Sets the user agent sent by clients.
    #[inline]
    pub fn user_agent(self, user_agent: UserAgent) -> ClientFactory {
        ClientFactory(Complete {
            config: self.0.config,
            user_agent,
            client_qos: ClientQos::Enabled,
            server_qos: ServerQos::AutomaticRetry,
            service_error: ServiceError::WrapInNewError,
            idempotency: Idempotency::ByMethod,
            node_selection_strategy: NodeSelectionStrategy::PinUntilError,
            error_parameter_format: ErrorParameterFormat::Legacy,
            cache_manager: CacheManager {
                uncached_inner: UncachedConfig {
                    metrics: None,
                    host_metrics: None,
                    #[cfg(not(target_arch = "wasm32"))]
                    blocking_handle: None,
                    conjure_runtime: Arc::new(ConjureRuntime::new()),
                },
                cache: WeakCache::new(STATE_CACHE_CAPACITY),
            },
        })
    }
}

impl ClientFactory {
    /// Sets the user agent sent by clients.
    #[inline]
    pub fn user_agent(mut self, user_agent: UserAgent) -> Self {
        self.0.user_agent = user_agent;
        self
    }

    /// Returns the configured user agent.
    #[inline]
    pub fn get_user_agent(&self) -> &UserAgent {
        &self.0.user_agent
    }

    /// Sets clients' rate limiting behavior.
    ///
    /// Defaults to `ClientQos::Enabled`.
    #[inline]
    pub fn client_qos(mut self, client_qos: ClientQos) -> Self {
        self.0.client_qos = client_qos;
        self
    }

    /// Returns the configured rate limiting behavior
    #[inline]
    pub fn get_client_qos(&self) -> ClientQos {
        self.0.client_qos
    }

    /// Sets clients' behavior in response to a QoS error from the server.
    ///
    /// Defaults to `ServerQos::AutomaticRetry`.
    #[inline]
    pub fn server_qos(mut self, server_qos: ServerQos) -> Self {
        self.0.server_qos = server_qos;
        self
    }

    /// Returns the configured QoS behavior.
    #[inline]
    pub fn get_server_qos(&self) -> ServerQos {
        self.0.server_qos
    }

    /// Sets clients' behavior in response to a service error from the server.
    ///
    /// Defaults to `ServiceError::WrapInNewError`.
    #[inline]
    pub fn service_error(mut self, service_error: ServiceError) -> Self {
        self.0.service_error = service_error;
        self
    }

    /// Returns the configured service error behavior.
    #[inline]
    pub fn get_service_error(&self) -> ServiceError {
        self.0.service_error
    }

    /// Sets clients' behavior to determine if a request is idempotent or not.
    ///
    /// Native connector timeouts before sending the request and retryable QoS responses are handled independently.
    ///
    /// Defaults to `Idempotency::ByMethod`.
    #[inline]
    pub fn idempotency(mut self, idempotency: Idempotency) -> Self {
        self.0.idempotency = idempotency;
        self
    }

    /// Returns the configured idempotency behavior.
    #[inline]
    pub fn get_idempotency(&self) -> Idempotency {
        self.0.idempotency
    }

    /// Sets the clients' strategy for selecting a node for a request.
    ///
    /// Defaults to `NodeSelectionStrategy::PinUntilError`.
    #[inline]
    pub fn node_selection_strategy(
        mut self,
        node_selection_strategy: NodeSelectionStrategy,
    ) -> Self {
        self.0.node_selection_strategy = node_selection_strategy;
        self
    }

    /// Returns the configured node selection strategy.
    #[inline]
    pub fn get_node_selection_strategy(&self) -> NodeSelectionStrategy {
        self.0.node_selection_strategy
    }

    /// Sets the format clients request that servers use when serializing Conjure error parameters.
    ///
    /// Defaults to `ErrorParameterFormat::Legacy`.
    #[inline]
    pub fn error_parameter_format(mut self, error_parameter_format: ErrorParameterFormat) -> Self {
        self.0.error_parameter_format = error_parameter_format;
        self
    }

    /// Returns the configured error parameter format.
    #[inline]
    pub fn get_error_parameter_format(&self) -> ErrorParameterFormat {
        self.0.error_parameter_format
    }

    /// Sets the metric registry used to register client metrics.
    ///
    /// Defaults to no registry.
    #[inline]
    pub fn metrics(mut self, metrics: Arc<MetricRegistry>) -> Self {
        self.0.cache_manager.uncached_mut().metrics = Some(metrics);
        self
    }

    /// Returns the configured metrics registry.
    #[inline]
    pub fn get_metrics(&self) -> Option<&Arc<MetricRegistry>> {
        self.0.cache_manager.uncached().metrics.as_ref()
    }

    /// Sets the host metrics registry used to track host performance.
    ///
    /// Defaults to no registry.
    #[inline]
    pub fn host_metrics(mut self, host_metrics: Arc<HostMetricsRegistry>) -> Self {
        self.0.cache_manager.uncached_mut().host_metrics = Some(host_metrics);
        self
    }

    /// Returns the configured host metrics registry.
    #[inline]
    pub fn get_host_metrics(&self) -> Option<&Arc<HostMetricsRegistry>> {
        self.0.cache_manager.uncached().host_metrics.as_ref()
    }

    /// Sets the Conjure runtime used to configure request and response encodings.
    ///
    /// Defaults to `ConjureRuntime::default()`.
    #[inline]
    pub fn conjure_runtime(mut self, conjure_runtime: Arc<ConjureRuntime>) -> Self {
        self.0.cache_manager.uncached_mut().conjure_runtime = conjure_runtime;
        self
    }

    /// Returns the configured Conjure runtime.
    pub fn get_conjure_runtime(&self) -> &Arc<ConjureRuntime> {
        &self.0.cache_manager.uncached().conjure_runtime
    }

    fn state_builder(&self, service: &str) -> StateBuilder {
        StateBuilder {
            service: service.to_string(),
            user_agent: self.0.user_agent.clone(),
            client_qos: self.0.client_qos,
            server_qos: self.0.server_qos,
            service_error: self.0.service_error,
            idempotency: self.0.idempotency,
            node_selection_strategy: self.0.node_selection_strategy,
            error_parameter_format: self.0.error_parameter_format,
            cache_manager: self.0.cache_manager.clone(),
        }
    }

    /// Creates a new client for the specified service.
    ///
    /// The client's configuration will automatically refresh to track changes in the factory's [`ServicesConfig`].
    ///
    /// If no configuration is present for the specified service in the [`ServicesConfig`], the client will
    /// immediately return an error for all requests.
    ///
    /// The method can return any type implementing the `conjure-http` [`AsyncService`] trait. This notably includes all
    /// Conjure-generated client types as well as the `conjure-runtime` [`Client`] itself.
    pub fn client<T>(&self, service: &str) -> Result<T, Error>
    where
        T: AsyncService<Client>,
    {
        self.client_inner(service)
            .map(|c| T::new(c, &self.0.cache_manager.uncached().conjure_runtime))
    }

    fn client_inner(&self, service: &str) -> Result<Client, Error> {
        let service_config = self.0.config.map({
            let service = service.to_string();
            move |c| c.merged_service(&service).unwrap_or_default()
        });
        let state_builder = self.state_builder(service);
        Self::raw_client(state_builder, service_config, None)
    }

    fn raw_client<T>(
        state_builder: T,
        service_config: Refreshable<ServiceConfig, Error>,
        override_host_index: Option<usize>,
    ) -> Result<Client, Error>
    where
        T: Borrow<StateBuilder> + 'static + Sync + Send,
    {
        let state = state_builder
            .borrow()
            .build(&service_config.get(), override_host_index)?;
        let state = Arc::new(ArcSwap::new(state));

        let subscription = service_config.try_subscribe({
            let state = state.clone();
            move |config| {
                let new_state = state_builder.borrow().build(config, override_host_index)?;
                state.store(new_state);
                Ok(())
            }
        })?;

        Ok(Client::new(state, Some(subscription)))
    }

    /// Creates a refreshable collection of clients, each corresponding to a separate replica of the
    /// service.
    ///
    /// # Note
    ///
    /// The client type `T` is assumed to be stateless - each instance will be recreated on every
    /// refresh.
    pub fn per_host_clients<T>(
        &self,
        service: &str,
    ) -> Result<Refreshable<PerHostClients<T>, Error>, Error>
    where
        T: AsyncService<Client> + 'static + Sync + Send,
    {
        self.per_host_clients_inner(service, T::new)
    }

    fn per_host_clients_inner<T>(
        &self,
        service: &str,
        make_client: impl Fn(Client, &Arc<ConjureRuntime>) -> T + 'static + Sync + Send,
    ) -> Result<Refreshable<PerHostClients<T>, Error>, Error>
    where
        T: 'static + Sync + Send,
    {
        let state_builder = Arc::new(self.state_builder(service));

        self.0
            .config
            .map({
                let service = service.to_string();
                move |c| c.merged_service(&service).unwrap_or_default()
            })
            .try_map({
                let mut client_handles = HashMap::<Host, ClientHandle>::new();
                move |c| {
                    let mut new_client_handles = HashMap::new();
                    let mut clients = HashMap::new();
                    let mut errors = vec![];

                    for (i, uri) in c.uris().iter().enumerate() {
                        let host = Host { uri: uri.clone() };
                        let host_config = service_config::Builder::from(c.clone())
                            .uris([uri.clone()])
                            .build();

                        let client_handle = match client_handles.remove(&host) {
                            Some(mut client_handle) => {
                                if let Err(es) = client_handle.handle.refresh(host_config) {
                                    errors.extend(es);
                                }
                                client_handle
                            }
                            None => {
                                let (host_config, handle) = Refreshable::new(host_config);
                                let client = match Self::raw_client(
                                    state_builder.clone(),
                                    host_config,
                                    Some(i),
                                ) {
                                    Ok(state) => state,
                                    Err(e) => {
                                        errors.push(e);
                                        continue;
                                    }
                                };
                                ClientHandle { client, handle }
                            }
                        };

                        clients.insert(
                            host.clone(),
                            make_client(
                                client_handle.client.clone(),
                                &state_builder.cache_manager.uncached().conjure_runtime,
                            ),
                        );
                        new_client_handles.insert(host, client_handle);
                    }

                    client_handles = new_client_handles;
                    match errors.pop() {
                        Some(e) => {
                            for e2 in errors {
                                warn!("error reloading per-host clients", error: e2);
                            }
                            Err(e)
                        }
                        None => Ok(PerHostClients { clients }),
                    }
                }
            })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ClientFactory {
    /// Returns the `Handle` to the tokio `Runtime` to be used by blocking clients.
    ///
    /// This has no effect on async clients.
    ///
    /// Defaults to a `conjure-runtime` internal `Runtime`.
    #[inline]
    pub fn blocking_handle(mut self, blocking_handle: Handle) -> Self {
        self.0.cache_manager.uncached_mut().blocking_handle = Some(blocking_handle);
        self
    }

    /// Returns the configured blocking handle.
    #[inline]
    pub fn get_blocking_handle(&self) -> Option<&Handle> {
        self.0.cache_manager.uncached().blocking_handle.as_ref()
    }

    /// Creates a new blocking client for the specified service.
    ///
    /// The client's configuration will automatically refresh to track changes in the factory's [`ServicesConfig`].
    ///
    /// If no configuration is present for the specified service in the [`ServicesConfig`], the client will
    /// immediately return an error for all requests.
    ///
    /// The method can return any type implementing the `conjure-http` [`Service`] trait. This notably includes all
    /// Conjure-generated client types as well as the `conjure-runtime` [`blocking::Client`] itself.
    pub fn blocking_client<T>(&self, service: &str) -> Result<T, Error>
    where
        T: Service<blocking::Client>,
    {
        self.blocking_client_inner(service)
            .map(|c| T::new(c, &self.0.cache_manager.uncached().conjure_runtime))
    }

    fn blocking_client_inner(&self, service: &str) -> Result<blocking::Client, Error> {
        self.client_inner(service).map(|client| blocking::Client {
            client,
            handle: self.0.cache_manager.uncached().blocking_handle.clone(),
        })
    }

    /// Creates a refreshable collection of blocking clients, each corresponding to a separate
    /// replica of the service.
    ///
    /// # Note
    ///
    /// The client type `T` is assumed to be stateless - each instance will be recreated on every
    /// refresh.
    pub fn blocking_per_host_clients<T>(
        &self,
        service: &str,
    ) -> Result<Refreshable<PerHostClients<T>, Error>, Error>
    where
        T: Service<blocking::Client> + 'static + Sync + Send,
    {
        self.per_host_clients_inner(service, {
            let handle = self.0.cache_manager.uncached().blocking_handle.clone();
            move |client, runtime| {
                T::new(
                    blocking::Client {
                        client,
                        handle: handle.clone(),
                    },
                    runtime,
                )
            }
        })
    }
}

struct ClientHandle {
    client: Client,
    handle: RefreshHandle<ServiceConfig, Error>,
}

struct StateBuilder {
    service: String,
    user_agent: UserAgent,
    client_qos: ClientQos,
    server_qos: ServerQos,
    service_error: ServiceError,
    idempotency: Idempotency,
    node_selection_strategy: NodeSelectionStrategy,
    error_parameter_format: ErrorParameterFormat,
    cache_manager: CacheManager,
}

impl StateBuilder {
    fn build(
        &self,
        config: &ServiceConfig,
        override_host_index: Option<usize>,
    ) -> Result<Arc<Cached<CachedConfig, ClientState>>, Error> {
        let mut builder = Client::builder()
            .service(&self.service)
            .user_agent(self.user_agent.clone())
            .from_config(config)
            .client_qos(self.client_qos)
            .server_qos(self.server_qos)
            .service_error(self.service_error)
            .idempotency(self.idempotency)
            .node_selection_strategy(self.node_selection_strategy)
            .error_parameter_format(self.error_parameter_format)
            .conjure_runtime(self.cache_manager.uncached().conjure_runtime.clone());

        if let Some(metrics) = self.cache_manager.uncached().metrics.clone() {
            builder = builder.metrics(metrics);
        }

        if let Some(host_metrics) = self.cache_manager.uncached().host_metrics.clone() {
            builder = builder.host_metrics(host_metrics);
        }

        if let Some(override_host_index) = override_host_index {
            builder = builder.override_host_index(override_host_index);
        }

        self.cache_manager
            .cache
            .get(&builder, Builder::cached_config, ClientState::new)
    }
}
