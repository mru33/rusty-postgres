export const environment = {
  production: false,
  /**
   * Base URL of the Rust backend.
   *
   * Empty string means "same origin": during development the Angular dev
   * server proxies `/api` to the Rust server at http://127.0.0.1:5051 (see
   * proxy.conf.json). When the UI is served by the Rust server itself, the
   * same relative URLs work without a proxy. Set this to an absolute origin
   * (for example "http://127.0.0.1:5051") only when the UI is hosted
   * somewhere else and CORS is configured.
   */
  apiBaseUrl: '',
};
