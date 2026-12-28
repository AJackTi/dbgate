const SETTING_PREFIXES = ['clickhouse_setting_', 'ch_'];

// Node has more ways how to configure certificates and proxies, NODE_EXTRA_CA_CERTS is supported also by the sidecar
function hasCustomNetworkSetup(isSecure) {
  const { NODE_TLS_REJECT_UNAUTHORIZED, NODE_USE_SYSTEM_CA, NODE_USE_ENV_PROXY, NODE_OPTIONS } = process.env;
  const options = [NODE_OPTIONS, ...process.execArgv].join(' ');
  if (NODE_USE_ENV_PROXY == '1' || options.includes('--use-env-proxy')) return true;
  return (
    isSecure &&
    (NODE_TLS_REJECT_UNAUTHORIZED == '0' ||
      NODE_USE_SYSTEM_CA == '1' ||
      /--use-(openssl|system)-ca|--tls-/.test(options))
  );
}

/**
 * Port of the configuration in @clickhouse/client. Parameters of the URL have precedence over the connection.
 *
 * @returns {any} null when the connection has to be opened by the JS driver
 */
function getClickhouseOptions({ databaseUrl, user, password, database }) {
  let url;
  const options = { user: user ?? 'default', password: password ?? '', database, settings: {}, requestTimeout: 30000 };
  let pathname = '/';
  try {
    url = new URL(databaseUrl ?? 'http://localhost:8123');
    if (url.username) options.user = decodeURIComponent(url.username);
    if (url.password) options.password = decodeURIComponent(url.password);
  } catch (err) {
    return null;
  }
  const isSecure = url.protocol == 'https:';
  if ((!isSecure && url.protocol != 'http:') || hasCustomNetworkSetup(isSecure)) return null;
  if (url.pathname.trim().length > 1) options.database = url.pathname.slice(1);

  for (const key of url.searchParams.keys()) {
    const value = url.searchParams.get(key);
    const settingPrefix = SETTING_PREFIXES.find(x => key.startsWith(x));
    if (settingPrefix) {
      options.settings[key.slice(settingPrefix.length)] = value;
    } else if (key == 'session_id') {
      options.sessionId = value;
    } else if (key == 'pathname') {
      pathname = value;
    } else if (key == 'request_timeout' && Number(value) >= 0) {
      options.requestTimeout = Number(value);
    } else {
      return null;
    }
  }

  const target = new URL(`${url.protocol}//${url.host}`);
  target.pathname = pathname;
  return {
    ...options,
    isSecure,
    host: url.hostname.replace(/^\[(.*)\]$/, '$1'),
    port: Number(url.port) || (isSecure ? 443 : 80),
    hostHeader: url.host,
    path: target.pathname,
  };
}

module.exports = { getClickhouseOptions };
