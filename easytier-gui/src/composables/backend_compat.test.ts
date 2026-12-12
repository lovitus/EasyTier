import { NetworkTypes } from 'easytier-frontend-lib'
import { expect, it, vi } from 'vitest'
import { parseStoredConfigs } from './backend'

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }))
vi.mock('@tauri-apps/plugin-os', () => ({ type: () => 'macos' }))

it('migrates legacy v3 localStorage networkList entries with boolean stealth_mode and preserves socks5_proxy', () => {
  const raw = JSON.stringify([
    {
      instance_id: '33333333-4444-5555-6666-777777777777',
      network_name: 'legacy-desktop-v3',
      network_secret: 'secret',
      dhcp: true,
      stealth_mode: true,
      stealth_window_secs: 60,
      enable_policy_proxy: true,
      transport_priority: 'wan:quic-brutal,quic,tcp;lan:udp',
      peer_urls: ['quic-brutal://203.0.113.10:11014?tx_mbps=100'],
      enable_socks5: true,
      socks5_port: 1080,
    },
    {
      config: {
        instance_id: '44444444-5555-6666-7777-888888888888',
        network_name: 'v4-loopback-socks5',
        network_secret: 'secret',
        stealth_mode: false,
        enable_socks5: true,
        socks5_port: 1085,
        socks5_proxy: 'socks5://meshuser:meshpass@127.0.0.1:1085',
      },
      source: 'user',
    },
  ])

  const stored = parseStoredConfigs(raw)
  expect(stored).toHaveLength(2)

  expect(stored[0].source).toBe('legacy')
  expect(stored[0].config.stealth_mode).toBe('')
  expect(stored[0].config.transport_priority).toBe('wan:quic-hy2,quic,tcp;lan:udp')
  expect(stored[0].config.peer_urls).toEqual(['quic-hy2://203.0.113.10:11014?tx_mbps=100'])

  const firstBackend = NetworkTypes.toBackendNetworkConfig(stored[0].config)
  expect(firstBackend.stealth_mode).toBe('')
  expect(firstBackend.socks5_port).toBe(1080)
  expect(firstBackend.socks5_proxy).toBeUndefined()

  expect(stored[1].source).toBe('user')
  expect(stored[1].config.stealth_mode).toBe('')
  const secondBackend = NetworkTypes.toBackendNetworkConfig(stored[1].config)
  expect(secondBackend.socks5_proxy).toBe('socks5://meshuser:meshpass@127.0.0.1:1085')
})
