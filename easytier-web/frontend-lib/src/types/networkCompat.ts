import {
  Action as AclAction,
  ChainType as AclChainType,
  Protocol as AclProtocol,
} from '../generated/proto/acl'
import type { NetworkConfig } from './network'

const UINT32_MAX = 0xffffffff
const UINT64_MAX = (1n << 64n) - 1n

type JsonRecord = Record<string, unknown>

export function prepareNetworkConfigForProtoJson(config: NetworkConfig): NetworkConfig {
  const prepared = dropUnsupportedJsonValues(applyLegacyAclDefaults(config)) as NetworkConfig
  const record = prepared as JsonRecord
  normalizeLegacyOptionalUint64(record, 'instance_recv_bps_limit')
  normalizeLegacyOptionalUint32(record, 'quic_tx_mbps')
  normalizeLegacyOptionalUint32(record, 'quic_rx_mbps')
  normalizeLegacyOptionalInt32(record, 'socks5_port')
  normalizeLegacyV3StealthAndTransports(record)
  return prepared
}

function applyLegacyAclDefaults(config: NetworkConfig): NetworkConfig {
  const acl = config.acl
  const aclV1 = acl?.acl_v1
  if (!Array.isArray(aclV1?.chains)) return config

  return {
    ...config,
    acl: {
      ...acl,
      acl_v1: {
        ...aclV1,
        chains: aclV1.chains.map((chain) => ({
          ...chain,
          chain_type: chain.chain_type ?? AclChainType.UnspecifiedChain,
          default_action: chain.default_action ?? AclAction.Allow,
          rules: (chain.rules ?? []).map((rule) => ({
            ...rule,
            protocol: rule.protocol ?? AclProtocol.Any,
            action: rule.action ?? AclAction.Allow,
          })),
        })),
      },
    },
  }
}

function dropUnsupportedJsonValues(value: unknown): unknown {
  if (value === undefined) return undefined
  if (typeof value === 'number' && !Number.isFinite(value)) return undefined
  // Form state may hold protobuf-ts bigint values (int64/uint64 fields such
  // as managed credential expiry); proto3 JSON represents them as strings,
  // and fromJson rejects raw bigints.
  if (typeof value === 'bigint') return value.toString()

  if (Array.isArray(value)) {
    return value.map(dropUnsupportedJsonValues).filter((v) => v !== undefined)
  }

  if (isJsonRecord(value)) {
    return Object.fromEntries(
      Object.entries(value)
        .map(([k, v]) => [k, dropUnsupportedJsonValues(v)])
        .filter(([, v]) => v !== undefined),
    )
  }

  return value
}

function isJsonRecord(value: unknown): value is JsonRecord {
  return typeof value === 'object' && value !== null
}

function normalizeLegacyOptionalUint32(obj: JsonRecord, key: string): void {
  const value = obj[key]
  if (value === undefined) return
  if (value === null || (typeof value === 'string' && value.trim() === '')) {
    delete obj[key]
    return
  }
  if (typeof value !== 'number' && typeof value !== 'string') {
    delete obj[key]
    return
  }

  const n = Number(value)
  if (!Number.isFinite(n) || n < 0 || n > UINT32_MAX) {
    delete obj[key]
    return
  }

  obj[key] = Math.trunc(n)
}

function normalizeLegacyOptionalUint64(obj: JsonRecord, key: string): void {
  const value = obj[key]
  if (typeof value !== 'string') return

  const trimmed = value.trim()
  if (!isPositiveUint64String(trimmed)) {
    delete obj[key]
    return
  }

  obj[key] = trimmed
}

function isPositiveUint64String(value: string): boolean {
  if (!/^\d+$/.test(value)) return false

  const n = BigInt(value)
  return n > 0n && n <= UINT64_MAX
}

function normalizeLegacyOptionalInt32(obj: JsonRecord, key: string): void {
  const value = obj[key]
  if (value === undefined) return
  if (value === null || (typeof value === 'string' && value.trim() === '')) {
    delete obj[key]
    return
  }
  if (typeof value !== 'number' && typeof value !== 'string') {
    delete obj[key]
    return
  }

  const n = Number(value)
  if (!Number.isFinite(n) || n < -0x80000000 || n > 0x7fffffff) {
    delete obj[key]
    return
  }

  obj[key] = Math.trunc(n)
}

function rewriteLegacyV3Url(value: unknown): unknown {
  if (typeof value !== 'string') return value
  return value.replace(/^(\s*)quic-brutal:\/\//i, '$1quic-hy2://')
}

function rewriteLegacyV3TransportPriority(raw: string): string {
  return raw
    .split(';')
    .map((clause) => {
      const colonIdx = clause.indexOf(':')
      const prefix = colonIdx >= 0 ? clause.slice(0, colonIdx + 1) : ''
      const rest = colonIdx >= 0 ? clause.slice(colonIdx + 1) : clause
      const rewritten = rest
        .split(',')
        .map((tok) => (tok.trim().toLowerCase() === 'quic-brutal' ? 'quic-hy2' : tok))
        .join(',')
      return `${prefix}${rewritten}`
    })
    .join(';')
}

function normalizeLegacyV3StealthAndTransports(obj: JsonRecord): void {
  const stealthMode = obj.stealth_mode
  if (typeof stealthMode === 'boolean') {
    obj.stealth_mode = ''
  } else if (typeof stealthMode === 'string') {
    const lower = stealthMode.trim().toLowerCase()
    if (lower === 'true' || lower === 'false') {
      obj.stealth_mode = ''
    }
  }

  if (typeof obj.transport_priority === 'string' && /quic-brutal/i.test(obj.transport_priority)) {
    obj.transport_priority = rewriteLegacyV3TransportPriority(obj.transport_priority)
  }

  if (typeof obj.public_server_url === 'string') {
    obj.public_server_url = rewriteLegacyV3Url(obj.public_server_url)
  }
  for (const listKey of ['peer_urls', 'listener_urls', 'mapped_listeners'] as const) {
    const arr = obj[listKey]
    if (Array.isArray(arr)) {
      obj[listKey] = arr.map(rewriteLegacyV3Url)
    }
  }
  if (Array.isArray(obj.peers)) {
    obj.peers = obj.peers.map((peer) => {
      if (isJsonRecord(peer) && typeof peer.uri === 'string') {
        return { ...peer, uri: rewriteLegacyV3Url(peer.uri) }
      }
      return peer
    })
  }
}
