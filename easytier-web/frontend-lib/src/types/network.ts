import { v4 as uuidv4 } from 'uuid'
import {
  NetworkConfig as NetworkConfigPb,
  NetworkingMethod,
  type NetworkPeerConfig,
  type NetworkConfig as ProtoNetworkConfig,
  type PortForwardConfig,
  type VpnPortalClientConfig,
  type VpnPortalConfig,
} from '../generated/proto/api_manage'
import { ScalarType } from '@protobuf-ts/runtime'
import { DnsRecordType, type DnsRecordRaw } from '../generated/proto/core_config'
import type { FlagMeta } from '../generated/proto/annotations'
import {
  VpnPortalClientState,
  VpnPortalInfo as VpnPortalInfoPb,
  type VpnPortalClientInfo,
  type VpnPortalInfo,
} from '../generated/proto/api_instance'
import {
  Action as AclAction,
  ChainType as AclChainType,
  Protocol as AclProtocol,
  type Acl,
  type AclV1,
  type Chain as AclChain,
  type GroupIdentity,
  type GroupInfo,
  type Rule as AclRule,
} from '../generated/proto/acl'
import {
  CompressionAlgoPb,
  Flags as FlagsPb,
  NatType,
  type PeerFeatureFlag,
  type Ipv6Inet,
  type SecureModeConfig,
} from '../generated/proto/common'
import { prepareNetworkConfigForProtoJson } from './networkCompat'

export { AclAction, AclChainType, AclProtocol, CompressionAlgoPb, DnsRecordType, NatType, NetworkingMethod }
export { VpnPortalClientState }
export type { Acl, AclChain, AclRule, AclV1, GroupIdentity, GroupInfo, NetworkPeerConfig, PeerFeatureFlag, PortForwardConfig, SecureModeConfig, VpnPortalClientConfig, VpnPortalClientInfo, VpnPortalConfig, VpnPortalInfo }

export const PEER_PROTOCOLS: { [proto: string]: number } = {
  'quic-hy2': 11014,
  'tls-stealth': 11014,
  tcp: 11010,
  udp: 11010,
  wg: 11011,
  ws: 11011,
  wss: 11012,
  quic: 11012,
  faketcp: 11013,
  http: 80,
  https: 443,
  txt: 0,
  srv: 0,
}

export const TRANSPORT_PRIORITY_PRESETS = [
  'auto',
  'stealth-first',
  'stealth-fallback',
  'speed-first',
  'compatibility-first',
] as const

export const STEALTH_FIRST_LISTENER_URLS = [
  'quic-hy2://0.0.0.0:11014',
  'tls-stealth://0.0.0.0:11014',
] as const

export const STEALTH_FALLBACK_LISTENER_URLS = [
  'quic-hy2://0.0.0.0:11014',
  'tls-stealth://0.0.0.0:11014',
  'tcp://0.0.0.0:11010',
  'udp://0.0.0.0:11010',
] as const

export const COMPATIBILITY_FIRST_LISTENER_URLS = [
  'quic-hy2://0.0.0.0:11014',
  'tls-stealth://0.0.0.0:11014',
  'tcp://0.0.0.0:11010',
  'udp://0.0.0.0:11010',
  'wg://0.0.0.0:11011',
  'ws://0.0.0.0:11011',
  'wss://0.0.0.0:11012',
  'quic://0.0.0.0:11012',
] as const

const KNOWN_UNTOUCHED_PRESET_LISTENER_LISTS: readonly (readonly string[])[] = [
  STEALTH_FIRST_LISTENER_URLS,
  STEALTH_FALLBACK_LISTENER_URLS,
  COMPATIBILITY_FIRST_LISTENER_URLS,
  ['quic-hy2://0.0.0.0:11014'],
  ['tcp://0.0.0.0:11010'],
  ['tcp://0.0.0.0:11010', 'udp://0.0.0.0:11010'],
  ['tcp://0.0.0.0:11010', 'udp://0.0.0.0:11010', 'wg://0.0.0.0:11011'],
  ['tcp://0.0.0.0:11010', 'udp://0.0.0.0:11010', 'wg://0.0.0.0:11011', 'ws://0.0.0.0:11011', 'wss://0.0.0.0:11012'],
  ['tcp://0.0.0.0:11010', 'udp://0.0.0.0:11010', 'wg://0.0.0.0:11011', 'ws://0.0.0.0:11011', 'wss://0.0.0.0:11012', 'quic://0.0.0.0:11012'],
  ['tcp://0.0.0.0:11010', 'udp://0.0.0.0:11010', 'ws://0.0.0.0:11011', 'wss://0.0.0.0:11012', 'wg://0.0.0.0:11011', 'quic://0.0.0.0:11012'],
  [
    'tcp://0.0.0.0:11010',
    'udp://0.0.0.0:11010',
    'ws://0.0.0.0:11011',
    'wss://0.0.0.0:11012',
    'wg://0.0.0.0:11011',
    'quic://0.0.0.0:11012',
    'quic-hy2://0.0.0.0:11014',
    'tls-stealth://0.0.0.0:11014',
  ],
]

function normalizeCanonicalListenerCandidate(raw: string): string {
  const trimmed = raw.trim()
  if (trimmed === 'ws://0.0.0.0:11011/' || trimmed === 'wss://0.0.0.0:11012/') {
    return trimmed.slice(0, -1)
  }
  return trimmed
}

export function getCanonicalPresetListenerUrls(preset: string | null | undefined): string[] | null {
  const normalized = (preset ?? '').trim().toLowerCase()
  switch (normalized) {
    case '':
    case 'auto':
    case 'stealth-fallback':
    case 'fallback':
      return [...STEALTH_FALLBACK_LISTENER_URLS]
    case 'stealth-first':
    case 'stealth':
    case 'stealth-only':
    case 'speed-first':
    case 'speed':
      return [...STEALTH_FIRST_LISTENER_URLS]
    case 'compatibility-first':
    case 'compatibility':
    case 'compat':
    case 'legacy':
    case 'latency-first':
      return [...COMPATIBILITY_FIRST_LISTENER_URLS]
    default:
      return null
  }
}

export function isUntouchedPresetListenerUrls(listenerUrls: readonly string[] | null | undefined): boolean {
  if (!listenerUrls || listenerUrls.length === 0) {
    return false
  }
  const normalized = listenerUrls.map(normalizeCanonicalListenerCandidate)
  return KNOWN_UNTOUCHED_PRESET_LISTENER_LISTS.some(
    (candidate) =>
      candidate.length === normalized.length
      && candidate.every((url, index) => url === normalized[index]),
  )
}

export function applyTransportPriorityPreset<
  T extends { transport_priority?: string; listener_urls?: string[] },
>(config: T, preset: string): T {
  config.transport_priority = preset
  const targetListeners = getCanonicalPresetListenerUrls(preset)
  if (targetListeners && isUntouchedPresetListenerUrls(config.listener_urls)) {
    config.listener_urls = targetListeners
  }
  return config
}

export interface ParsedEndpointUrl {
  proto: string
  host: string
  port: number | null
  path: string
}

export function supportsEndpointUrlPath(proto: string): boolean {
  return proto === 'ws' || proto === 'wss' || proto === 'http' || proto === 'https'
}

export function supportsEndpointUrlQuery(proto: string): boolean {
  return proto === 'quic-hy2' || proto === 'tls-stealth'
}

export function getFallbackEndpointProto(protos: { [proto: string]: number } = PEER_PROTOCOLS): string {
  if ('quic-hy2' in protos) return 'quic-hy2'
  return Object.keys(protos)[0] ?? 'quic-hy2'
}

export function getFallbackEndpointPort(
  proto: string,
  protos: { [proto: string]: number } = PEER_PROTOCOLS,
): number {
  if (proto in protos) return protos[proto]
  return 'quic-hy2' in protos ? 11014 : 11010
}

export function normalizeEndpointUrlSuffix(proto: string, rawSuffix: string | null | undefined): string {
  const trimmed = (rawSuffix ?? '').trim()
  if (!trimmed) {
    return ''
  }
  if (supportsEndpointUrlPath(proto)) {
    return trimmed.startsWith('/') || trimmed.startsWith('?') || trimmed.startsWith('#')
      ? trimmed
      : `/${trimmed}`
  }
  if (supportsEndpointUrlQuery(proto)) {
    if (trimmed === '?' || trimmed === '/') {
      return ''
    }
    if (trimmed.startsWith('/?')) {
      return trimmed.slice(1)
    }
    if (trimmed.startsWith('?') || trimmed.startsWith('#')) {
      return trimmed
    }
    if (trimmed.startsWith('/')) {
      const rest = trimmed.slice(1).trim()
      return rest ? `?${rest}` : ''
    }
    return `?${trimmed}`
  }
  return trimmed.startsWith('?') || trimmed.startsWith('#') ? trimmed : ''
}

export function parseEndpointUrl(
  val: string | null | undefined,
  protos: { [proto: string]: number } = PEER_PROTOCOLS,
): ParsedEndpointUrl {
  const fallbackProto = getFallbackEndpointProto(protos)
  const getValidPort = (portStr: string, proto: string) => {
    const p = parseInt(portStr, 10)
    return Number.isNaN(p) ? getFallbackEndpointPort(proto, protos) : p
  }
  const parseByPattern = (input: string): ParsedEndpointUrl | null => {
    const trimmed = input.trim()
    if (!trimmed) {
      return null
    }
    const match = trimmed.match(/^([\w+.-]+):\/\/(.*)$/)
    const proto = match ? match[1] : fallbackProto
    const rest = match ? match[2] : trimmed
    const pathStart = rest.search(/[/?#]/)
    const authority = pathStart >= 0 ? rest.slice(0, pathStart) : rest
    const rawPath = pathStart >= 0 ? rest.slice(pathStart) : ''
    const path = supportsEndpointUrlQuery(proto) && rawPath.startsWith('/?')
      ? rawPath.slice(1)
      : rawPath
    if (!authority) {
      return null
    }
    const hostAndMaybePort = authority.includes('@')
      ? authority.slice(authority.lastIndexOf('@') + 1)
      : authority
    if (hostAndMaybePort.startsWith('[')) {
      const ipv6End = hostAndMaybePort.indexOf(']')
      if (ipv6End > 0) {
        const host = hostAndMaybePort.slice(0, ipv6End + 1)
        const remain = hostAndMaybePort.slice(ipv6End + 1)
        // null = no explicit port in URL; do not fabricate a default
        const port: number | null = remain.startsWith(':') ? getValidPort(remain.slice(1), proto) : null
        return { proto, host, port, path }
      }
    }
    const portMatch = hostAndMaybePort.match(/^(.*):(\d+)$/)
    const host = portMatch ? portMatch[1] : hostAndMaybePort
    // null = no explicit port in URL; buildEndpointUrl will omit the port entirely,
    // preserving the protocol's implied standard port (e.g. 443 for wss://).
    const port: number | null = portMatch ? parseInt(portMatch[2], 10) : null
    return { proto, host, port, path }
  }

  if (!val) {
    return {
      proto: fallbackProto,
      host: '',
      port: getFallbackEndpointPort(fallbackProto, protos),
      path: '',
    }
  }
  const parsedByPattern = parseByPattern(val)
  if (parsedByPattern) {
    return parsedByPattern
  }
  return { proto: fallbackProto, host: '', port: null, path: '' }
}

export function buildEndpointUrl(
  value: ParsedEndpointUrl,
  protos: { [proto: string]: number } = PEER_PROTOCOLS,
  forceDefaultHost = false,
  defaultHost = '0.0.0.0',
): string | null {
  const fallbackProto = getFallbackEndpointProto(protos)
  const proto = value.proto || fallbackProto
  const rawHost = (value.host ?? '').trim()
  const host = rawHost || (forceDefaultHost ? defaultHost : '')
  const suffix = normalizeEndpointUrlSuffix(proto, value.path)
  if (!host) {
    return null
  }
  // Omit port when the protocol uses no port (protos value = 0), or when the
  // original URL had no explicit port (port === null) – avoids overwriting an
  // implicit standard port (e.g. 443 for wss) with an EasyTier default (11012).
  if (protos[proto] === 0 || value.port === null) {
    return `${proto}://${host}${suffix}`
  }
  return `${proto}://${host}:${value.port}${suffix}`
}

export const STEALTH_MODE_OPTIONS = [
  'h3',
  'salamander',
] as const

// Configuration JSON uses transparent repeated wrappers, as Rust Serde does.
// Derive the value types from the protocol schema rather than copying fields.
type ConfigJson<T> = T extends { items: Array<infer Item> }
  ? ConfigJson<Item>[]
  : T extends DnsRecordRaw
    ? ConfigJson<Omit<T, 'type'>>
      & { type: DnsRecordType | keyof typeof DnsRecordType }
    : T extends object ? { [Key in keyof T]: ConfigJson<T[Key]> } : T

export type DnsConfig = ConfigJson<NonNullable<ProtoNetworkConfig['dns']>>
export type DnsRecord = ConfigJson<DnsRecordRaw>

export type NetworkConfig = Omit<
  ProtoNetworkConfig,
  | 'instance_id'
  | 'instance_recv_bps_limit'
  | 'mtu'
  | 'networking_method'
  | 'dns'
  | 'quic_tx_mbps'
  | 'quic_rx_mbps'
> & {
  instance_id: string
  dns?: DnsConfig
  mtu: number | null
  instance_recv_bps_limit: number | string | null
  networking_method: NetworkingMethod | string
  quic_tx_mbps?: number | null
  quic_rx_mbps?: number | null
  /// Form-only field: an admin-issued credential secret for joining as a
  /// temporary device. Saved as secure_mode.local_private_key with an empty
  /// network_secret - the CLI `--credential` equivalent.
  credential_secret?: string
}

export type NormalizedAclV1 = AclV1 & {
  group: GroupInfo
}

const UINT64_MAX = (1n << 64n) - 1n

interface NetworkingConfigFields {
  peer_urls: string[]
  peers?: NetworkPeerConfig[]
  public_server_url?: string
  networking_method?: NetworkingMethod | string
}

interface NetworkingMethodOptions {
  fillPeerUrlsFromPeers?: boolean
}

function emptyGroupInfo(): GroupInfo {
  return {
    declares: [],
    members: [],
  }
}

function emptyAcl(): Acl {
  return {
    acl_v1: {
      group: emptyGroupInfo(),
      chains: [],
    },
  }
}

/** A flag of `common.Flags` that carries an annotation. */
interface AnnotatedFlag {
  /** The name the management API uses for the flag. */
  field: string
  /** Whether the schema types the flag as a boolean. */
  boolean: boolean
  meta: FlagMeta
}

const annotatedFlags: AnnotatedFlag[] = FlagsPb.fields.flatMap((flag) => {
  const meta = flag.options?.['easytier.flag'] as FlagMeta | undefined
  if (!meta) return []

  return [{
    field: meta.api?.field ?? flag.name,
    boolean: flag.kind === 'scalar' && flag.T === ScalarType.BOOL,
    meta,
  }]
})

/** The value a flag's annotation declares, as the flag itself is typed. */
function declaredValue(flag: AnnotatedFlag): boolean {
  const declared = flag.meta.default === 'true'

  return flag.meta.api?.negate ? !declared : declared
}

/**
 * The value a flag runs with when the configuration does not state one, so a
 * form shows what an unset flag means instead of showing it as off.
 */
export function defaultFlagValue(field: keyof NetworkConfig): boolean {
  const flag = annotatedFlags.find((flag) => flag.field === field)

  return flag ? declaredValue(flag) : false
}

/** The flags the management API carries, so a form's value reaches the backend. */
export function apiCarries(field: string): boolean {
  return NetworkConfigPb.fields.some((declared) => declared.name === field)
}

/**
 * The flags a config form offers as checkboxes, in schema order: every boolean
 * flag the message declares that the management API carries, less the deprecated ones.
 */
export function formFlags(): { field: keyof NetworkConfig; help: string }[] {
  return annotatedFlags
    .filter((flag) => flag.boolean && !flag.meta.deprecated && apiCarries(flag.field))
    .map((flag) => ({ field: flag.field as keyof NetworkConfig, help: `${flag.field}_help` }))
}

/** The value the schema declares for every boolean flag, by form field. */
function newFlagValues(): Record<string, boolean> {
  const values: Record<string, boolean> = {}
  for (const flag of annotatedFlags) {
    if (flag.boolean) values[flag.field] = declaredValue(flag)
  }

  return values
}

export function DEFAULT_NETWORK_CONFIG(): NetworkConfig {
  return {
    ...NetworkConfigPb.create(),
    dns: undefined,

    instance_id: uuidv4(),

    dhcp: true,
    virtual_ipv4: '',
    network_length: 24,
    network_name: 'easytier',
    network_secret: '',
    credential_file: '',

    networking_method: NetworkingMethod.Manual,
    public_server_url: '',
    peer_urls: [],

    proxy_cidrs: [],

    advanced_settings: false,

    listener_urls: [
      ...STEALTH_FALLBACK_LISTENER_URLS,
    ],
    ...newFlagValues(),
    dev_name: '',

    ipv6_public_addr_auto: false,
    enable_relay_network_whitelist: false,
    relay_network_whitelist: [],
    enable_manual_routes: false,
    routes: [],
    exit_nodes: [],
    enable_socks5: false,
    socks5_port: 1080,
    mtu: null,
    instance_recv_bps_limit: null,
    mapped_listeners: [],
    port_forwards: [],
    acl: emptyAcl(),
  }
}

function cleanPeerUrls(urls: string[] | undefined): string[] {
  return (urls ?? []).map((url) => url.trim()).filter((url) => url.length > 0)
}

function cleanNetworkPeers(peers: NetworkPeerConfig[] | undefined): NetworkPeerConfig[] {
  return (peers ?? [])
    .map((peer) => ({
      ...peer,
      uri: peer.uri.trim(),
    }))
    .filter((peer) => peer.uri.length > 0)
}

function peersFromUrls(urls: string[], existingPeers: NetworkPeerConfig[]): NetworkPeerConfig[] {
  const peersByUri = new Map<string, NetworkPeerConfig>()
  for (const peer of existingPeers) {
    if (!peersByUri.has(peer.uri)) {
      peersByUri.set(peer.uri, peer)
    }
  }

  return urls.map((uri) => ({
    ...(peersByUri.get(uri) ?? {}),
    uri,
  }))
}

export function ensureAclRuleLists(rule: AclRule): AclRule {
  rule.ports ??= []
  rule.source_ips ??= []
  rule.destination_ips ??= []
  rule.source_ports ??= []
  rule.source_groups ??= []
  rule.destination_groups ??= []
  return rule
}

export function ensureAclChain(chain: AclChain): AclChain {
  chain.rules ??= []
  chain.rules.forEach(ensureAclRuleLists)
  return chain
}

export function ensureGroupInfo(group: GroupInfo): GroupInfo {
  group.declares ??= []
  group.members ??= []
  return group
}

export function ensureAclV1(acl: Acl): NormalizedAclV1 {
  acl.acl_v1 ??= { chains: [], group: emptyGroupInfo() }
  acl.acl_v1.chains ??= []
  acl.acl_v1.chains.forEach(ensureAclChain)
  acl.acl_v1.group = ensureGroupInfo(acl.acl_v1.group ?? emptyGroupInfo())
  return acl.acl_v1 as NormalizedAclV1
}

function normalizeAcl(acl: Acl | undefined): Acl {
  const source = acl ?? emptyAcl()
  const aclV1 = source.acl_v1 ?? { chains: [], group: emptyGroupInfo() }
  return {
    ...source,
    acl_v1: {
      ...aclV1,
      chains: (aclV1.chains ?? []).map((chain) => ({
        ...chain,
        rules: (chain.rules ?? []).map((rule) => ({ ...ensureAclRuleLists({ ...rule }) })),
      })),
      group: ensureGroupInfo({
        ...(aclV1.group ?? emptyGroupInfo()),
        declares: aclV1.group?.declares ?? [],
        members: aclV1.group?.members ?? [],
      }),
    },
  }
}

function isGroupInfoEmpty(group: GroupInfo | undefined): boolean {
  return (group?.declares?.length ?? 0) === 0 && (group?.members?.length ?? 0) === 0
}

function isAclEmpty(acl: Acl | undefined): boolean {
  const aclV1 = acl?.acl_v1
  return !aclV1 || ((aclV1.chains?.length ?? 0) === 0 && isGroupInfoEmpty(aclV1.group))
}

function normalizeUint64ForInput(v: bigint | number | string | null | undefined): number | string | null {
  if (v == null) return null

  try {
    const n = typeof v === 'bigint' ? v : BigInt(v)
    if (n === 0n || n > UINT64_MAX) return null
    return n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n.toString()
  } catch {
    return null
  }
}

function normalizeNumberForInput(v: number | string | null | undefined): number | null {
  if (v == null || (typeof v === 'string' && v.trim() === '')) return null
  if (typeof v !== 'number' && typeof v !== 'string') return null
  const n = Number(v)
  return Number.isFinite(n) ? n : null
}

function normalizeOptionalUint32(v: number | string | null | undefined): number | undefined {
  const n = normalizeNumberForInput(v)
  if (n === null || n < 0 || n > 0xffffffff) return undefined
  return Math.trunc(n)
}

function toBackendUint64(v: number | bigint | string | null | undefined): bigint | undefined {
  if (v == null || v === '') return undefined
  try {
    const n = typeof v === 'bigint' ? v : BigInt(v)
    return n > 0n && n <= UINT64_MAX ? n : undefined
  } catch {
    return undefined
  }
}

function applyNetworkingMethod(
  config: NetworkingConfigFields,
  options: NetworkingMethodOptions = {},
): void {
  const existingPeers = cleanNetworkPeers(config.peers)
  config.peer_urls = cleanPeerUrls(config.peer_urls)
  if (options.fillPeerUrlsFromPeers && config.peer_urls.length === 0 && existingPeers.length > 0) {
    config.peer_urls = existingPeers.map((peer) => peer.uri)
  }

  const publicServerUrl = config.public_server_url?.trim() ?? ''
  const networkingMethod = config.networking_method ?? NetworkingMethod.Manual

  switch (networkingMethod) {
    case NetworkingMethod.PublicServer:
      config.peer_urls = publicServerUrl
        ? [publicServerUrl]
        : (options.fillPeerUrlsFromPeers ? existingPeers.map((peer) => peer.uri) : [])
      break
    case NetworkingMethod.Manual:
      break
    case NetworkingMethod.Standalone:
    default:
      config.peer_urls = []
      break
  }

  config.networking_method = NetworkingMethod.Manual
  config.public_server_url = ''
  config.peers = peersFromUrls(config.peer_urls, existingPeers)
}

export function normalizeNetworkConfig(config: NetworkConfig): NetworkConfig {
  const { dns, ...protoConfig } = prepareNetworkConfigForProtoJson(config)
  const normalized = NetworkConfigPb.fromJson(protoConfig as any, {
    ignoreUnknownFields: true,
  }) as unknown as NetworkConfig
  normalized.dns = dns

  applyNetworkingMethod(normalized, { fillPeerUrlsFromPeers: true })
  normalized.mtu = normalizeNumberForInput(normalized.mtu)
  normalized.instance_recv_bps_limit = normalizeUint64ForInput(
    normalized.instance_recv_bps_limit as any,
  )
  normalized.quic_tx_mbps = normalizeOptionalUint32(normalized.quic_tx_mbps)
  normalized.quic_rx_mbps = normalizeOptionalUint32(normalized.quic_rx_mbps)
  normalized.proxy_cidrs ??= []
  normalized.listener_urls ??= []
  normalized.relay_network_whitelist ??= []
  normalized.routes ??= []
  normalized.exit_nodes ??= []
  normalized.mapped_listeners ??= []
  normalized.port_forwards ??= []
  if (normalized.vpn_portal_config) {
    normalized.vpn_portal_config.clients ??= []
    normalized.vpn_portal_config.clients.forEach((client) => {
      client.groups ??= []
    })
  }
  normalized.acl = config.acl === undefined ? undefined : normalizeAcl(normalized.acl)

  // A credential-mode instance (no network secret, private key from the
  // admin-issued credential) surfaces its key in the form's credential
  // field instead of a raw secure_mode key.
  normalized.credential_secret = config.credential_secret
  if (!normalized.network_secret && normalized.secure_mode?.local_private_key) {
    normalized.credential_secret ??= normalized.secure_mode.local_private_key
    normalized.secure_mode = { enabled: true }
  }

  return normalized
}

export function toBackendNetworkConfig(config: NetworkConfig): NetworkConfig {
  const { dns, ...protoConfig } = prepareNetworkConfigForProtoJson(config)
  const backend = NetworkConfigPb.fromJson(protoConfig as any, {
    ignoreUnknownFields: true,
  })

  applyNetworkingMethod(backend)
  backend.mtu = normalizeNumberForInput(config.mtu) ?? undefined
  backend.instance_recv_bps_limit = toBackendUint64(config.instance_recv_bps_limit)
  backend.quic_tx_mbps = normalizeOptionalUint32(config.quic_tx_mbps)
  backend.quic_rx_mbps = normalizeOptionalUint32(config.quic_rx_mbps)
  const socks5Proxy = typeof config.socks5_proxy === 'string' ? config.socks5_proxy.trim() : ''
  backend.socks5_proxy = socks5Proxy || undefined
  if (config.acl === undefined || isAclEmpty(config.acl)) {
    backend.acl = undefined
  }

  // The form credential field compiles into the credential-identity shape:
  // empty network secret plus secure mode keyed by the credential (the CLI
  // `--credential` equivalent); the node derives the matching public key.
  const credentialSecret = (config.credential_secret ?? '').trim()
  if (credentialSecret) {
    backend.network_secret = undefined
    backend.secure_mode = { enabled: true, local_private_key: credentialSecret }
  }

  const result = NetworkConfigPb.toJson(backend, {
    useProtoFieldName: true,
  }) as unknown as NetworkConfig
  if (dns !== undefined) result.dns = dns
  return result
}

export function normalizeVpnPortalInfo(info: unknown): VpnPortalInfo {
  return VpnPortalInfoPb.fromJson(info as any, { ignoreUnknownFields: true })
}

export interface NetworkInstance {
  instance_id: string

  running: boolean
  error_msg: string

  detail?: NetworkInstanceRunningInfo
}

export interface NetworkInstanceRunningInfo {
  dev_name: string
  my_node_info: NodeInfo
  events: Array<string>,
  routes: Route[]
  peers: PeerInfo[]
  peer_route_pairs: PeerRoutePair[]
  running: boolean
  error_msg?: string
}

export interface Ipv4Addr {
  addr: number
}

export interface Ipv4Inet {
  address: Ipv4Addr
  network_length: number
}

export interface Ipv6Addr {
  part1: number
  part2: number
  part3: number
  part4: number
}

export interface Url {
  url: string
}

export interface NodeInfo {
  virtual_ipv4: Ipv4Inet,
  virtual_ipv6?: Ipv6Inet,
  hostname: string
  version: string
  ips: {
    public_ipv4: Ipv4Addr
    interface_ipv4s: Ipv4Addr[]
    public_ipv6: Ipv6Addr
    interface_ipv6s: Ipv6Addr[]
    listeners: {
      serialization: string
      scheme_end: number
      username_end: number
      host_start: number
      host_end: number
      host: any
      port?: number
      path_start: number
      query_start?: number
      fragment_start?: number
    }[]
  }
  stun_info: StunInfo
  listeners: Url[]
  peer_id: number
}

export interface StunInfo {
  udp_nat_type?: number | string
  tcp_nat_type?: number | string
  last_update_time?: number | string
}

export interface Route {
  peer_id: number
  ipv4_addr: Ipv4Inet | string | null
  next_hop_peer_id: number
  cost: number
  proxy_cidrs: string[]
  hostname: string
  stun_info?: StunInfo
  feature_flag?: PeerFeatureFlag
  inst_id: string
  version: string
}

export interface PeerInfo {
  peer_id: number
  conns: PeerConnInfo[]
  default_conn_id?: CommonUuid
}

export interface PeerConnInfo {
  conn_id: string
  my_peer_id: number
  is_client: boolean
  peer_id: number
  features: string[]
  tunnel?: TunnelInfo
  stats?: PeerConnStats
  loss_rate?: number | string
}

export interface PeerRoutePair {
  route: Route
  peer?: PeerInfo
}

export interface UrlPb {
  url: string
}

export interface TunnelInfo {
  tunnel_type: string
  local_addr: UrlPb
  remote_addr: UrlPb
}

export interface PeerConnStats {
  rx_bytes: number | string
  tx_bytes: number | string
  rx_packets: number | string
  tx_packets: number | string
  latency_us: number | string
}

export interface CommonUuid {
  part1?: number
  part2?: number
  part3?: number
  part4?: number
}

// 添加新行
export const addRow = (rows: PortForwardConfig[]) => {
  rows.push({
    proto: 'tcp',
    bind_ip: '',
    bind_port: 65535,
    dst_ip: '',
    dst_port: 65535,
  });
};

// 删除行
export const removeRow = (index: number, rows: PortForwardConfig[]) => {
  rows.splice(index, 1);
};

export enum EventType {
  TunDeviceReady = 'TunDeviceReady', // string
  TunDeviceError = 'TunDeviceError', // string

  PeerAdded = 'PeerAdded', // number
  PeerRemoved = 'PeerRemoved', // number
  PeerConnAdded = 'PeerConnAdded', // PeerConnInfo
  PeerConnRemoved = 'PeerConnRemoved', // PeerConnInfo

  ListenerAdded = 'ListenerAdded', // any
  ListenerAddFailed = 'ListenerAddFailed', // any, string
  ListenerAcceptFailed = 'ListenerAcceptFailed', // any, string
  ConnectionAccepted = 'ConnectionAccepted', // string, string
  ConnectionError = 'ConnectionError', // string, string, string

  Connecting = 'Connecting', // any
  ConnectError = 'ConnectError', // string, string, string

  VpnPortalStarted = 'VpnPortalStarted', // string
  VpnPortalClientConnected = 'VpnPortalClientConnected', // string, string
  VpnPortalClientDisconnected = 'VpnPortalClientDisconnected', // string, string, string

  DhcpIpv6Changed = 'DhcpIpv6Changed',
  DhcpIpv6Conflicted = 'DhcpIpv6Conflicted',
  DhcpIpv4Changed = 'DhcpIpv4Changed', // ipv4 | null, ipv4 | null
  DhcpIpv4Conflicted = 'DhcpIpv4Conflicted', // ipv4 | null

  PortForwardAdded = 'PortForwardAdded', // PortForwardConfigPb

  ProxyCidrsUpdated = 'ProxyCidrsUpdated', // string[], string[]

  UdpBroadcastRelayStartResult = 'UdpBroadcastRelayStartResult', // { capture_backend?: string, error?: string }
}
