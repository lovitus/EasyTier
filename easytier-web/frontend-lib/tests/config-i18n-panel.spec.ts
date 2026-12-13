import { mount } from '@vue/test-utils'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h, nextTick, reactive, ref, vShow, withDirectives } from 'vue'
import Config from '../src/components/Config.vue'
import I18nUtils from '../src/modules/i18n'
import { DEFAULT_NETWORK_CONFIG, type NetworkConfig } from '../src/types/network'

const PassThrough = defineComponent({
  name: 'PassThrough',
  setup(_, { slots }) {
    return () => h('div', slots.default?.())
  },
})

const ToggleablePanelStub = defineComponent({
  name: 'Panel',
  props: {
    header: String,
    toggleable: Boolean,
    collapsed: Boolean,
  },
  setup(props, { slots }) {
    const isCollapsed = ref(Boolean(props.collapsed))
    return () =>
      h('div', { class: 'p-panel', 'data-header': props.header }, [
        h('div', { class: 'p-panel-header' }, [
          h('span', { class: 'p-panel-title' }, props.header),
          props.toggleable
            ? h(
                'button',
                {
                  type: 'button',
                  class: 'p-panel-toggle-button',
                  'aria-label': props.header,
                  'aria-expanded': String(!isCollapsed.value),
                  onClick: () => {
                    isCollapsed.value = !isCollapsed.value
                  },
                },
                isCollapsed.value ? '+' : '-',
              )
            : null,
        ]),
        withDirectives(
          h('div', { class: 'p-panel-content-container' }, [
            h('div', { class: 'p-panel-content' }, slots.default?.()),
          ]),
          [[vShow, !isCollapsed.value]],
        ),
      ])
  },
})

const InputTextStub = defineComponent({
  name: 'InputText',
  props: {
    modelValue: [String, Number],
    id: String,
    disabled: Boolean,
  },
  emits: ['update:modelValue'],
  setup(props, { attrs, emit }) {
    return () =>
      h('input', {
        ...attrs,
        id: props.id,
        disabled: props.disabled,
        value: props.modelValue ?? '',
        onInput: (event: Event) => emit('update:modelValue', (event.target as HTMLInputElement).value),
      })
  },
})

const PasswordStub = defineComponent({
  name: 'Password',
  props: {
    modelValue: [String, Number],
    id: String,
    disabled: Boolean,
  },
  emits: ['update:modelValue'],
  setup(props, { attrs, emit }) {
    return () =>
      h('input', {
        ...attrs,
        id: props.id,
        disabled: props.disabled,
        type: 'password',
        value: props.modelValue ?? '',
        onInput: (event: Event) => emit('update:modelValue', (event.target as HTMLInputElement).value),
      })
  },
})

const InputNumberStub = defineComponent({
  name: 'InputNumber',
  props: {
    modelValue: Number,
    id: String,
    inputId: String,
    disabled: Boolean,
  },
  emits: ['update:modelValue'],
  setup(props, { attrs, emit }) {
    return () =>
      h('input', {
        ...attrs,
        id: props.id ?? props.inputId,
        disabled: props.disabled,
        type: 'number',
        value: props.modelValue ?? '',
        onInput: (event: Event) => {
          const value = (event.target as HTMLInputElement).value
          emit('update:modelValue', value === '' ? null : Number(value))
        },
      })
  },
})

const CheckboxStub = defineComponent({
  name: 'Checkbox',
  props: {
    modelValue: Boolean,
    inputId: String,
  },
  emits: ['update:modelValue'],
  setup(props, { attrs, emit }) {
    return () =>
      h('input', {
        ...attrs,
        id: props.inputId,
        checked: props.modelValue,
        type: 'checkbox',
        onChange: (event: Event) => emit('update:modelValue', (event.target as HTMLInputElement).checked),
      })
  },
})

const ToggleButtonStub = defineComponent({
  name: 'ToggleButton',
  props: {
    modelValue: Boolean,
    onLabel: String,
    offLabel: String,
  },
  emits: ['update:modelValue'],
  setup(props, { emit }) {
    return () =>
      h(
        'button',
        {
          type: 'button',
          onClick: () => emit('update:modelValue', !props.modelValue),
        },
        props.modelValue ? props.onLabel : props.offLabel,
      )
  },
})

const ListInputStub = defineComponent({
  name: 'ListInputStub',
  props: {
    modelValue: Array,
    id: String,
    inputId: String,
  },
  emits: ['update:modelValue', 'complete'],
  setup(props, { attrs }) {
    return () =>
      h('input', {
        ...attrs,
        id: props.id ?? props.inputId,
        value: (props.modelValue ?? []).join(','),
      })
  },
})

const SelectButtonStub = defineComponent({
  name: 'SelectButton',
  props: {
    modelValue: String,
    options: Array,
  },
  emits: ['update:modelValue'],
  setup(props, { emit }) {
    return () =>
      h(
        'select',
        {
          value: props.modelValue,
          onChange: (event: Event) => emit('update:modelValue', (event.target as HTMLSelectElement).value),
        },
        (props.options ?? []).map((option) => h('option', { value: String(option) }, String(option))),
      )
  },
})

const ButtonStub = defineComponent({
  name: 'Button',
  props: {
    label: String,
    icon: String,
    disabled: Boolean,
  },
  emits: ['click'],
  setup(props, { slots, emit }) {
    return () =>
      h(
        'button',
        {
          type: 'button',
          disabled: props.disabled,
          onClick: (event: MouseEvent) => emit('click', event),
        },
        slots.default?.() ?? props.label ?? props.icon,
      )
  },
})

const DialogStub = defineComponent({
  name: 'Dialog',
  props: {
    visible: Boolean,
  },
  setup(props, { slots }) {
    return () => h('div', { hidden: !props.visible }, [slots.default?.(), slots.footer?.()])
  },
})

const AclManagerStub = defineComponent({
  name: 'AclManager',
  props: {
    modelValue: Object,
  },
  setup(props) {
    return () => h('pre', JSON.stringify(props.modelValue))
  },
})

afterEach(() => {
  vi.restoreAllMocks()
})

describe('Config.vue real vue-i18n Advanced Settings panel expansion', () => {
  it.each([
    {
      lang: 'cn',
      advancedHeader: '高级设置',
      expectedPlaceholder: '1080、127.0.0.1:1080 或 socks5://user:pass@127.0.0.1:1080',
    },
    {
      lang: 'en',
      advancedHeader: 'Advanced Settings',
      expectedPlaceholder: '1080, 127.0.0.1:1080, or socks5://user:pass@127.0.0.1:1080',
    },
  ])(
    'expands Advanced Settings cleanly without vue-i18n SyntaxError in $lang locale',
    async ({ lang, advancedHeader, expectedPlaceholder }) => {
      // Production builds of vue-i18n throw SyntaxError on invalid linked-message syntax (e.g. unescaped '@').
      // Enforce the same fail-fast behavior under test so slot render failures are never masked by dev fallbacks.
      const originalConsoleError = console.error
      const originalConsoleWarn = console.warn
      const failOnI18nCompileError = (...args: unknown[]) => {
        const text = args.map((item) => String(item)).join(' ')
        if (text.includes('Message compilation error') || text.includes('Invalid linked format')) {
          throw new SyntaxError(text)
        }
      }
      vi.spyOn(console, 'error').mockImplementation((...args: unknown[]) => {
        failOnI18nCompileError(...args)
        originalConsoleError(...args)
      })
      vi.spyOn(console, 'warn').mockImplementation((...args: unknown[]) => {
        failOnI18nCompileError(...args)
        originalConsoleWarn(...args)
      })

      await I18nUtils.loadLanguageAsync(lang)

      const curNetwork = reactive({
        ...DEFAULT_NETWORK_CONFIG(),
        enable_socks5: false,
      }) as NetworkConfig

      const tooltips: string[] = []
      const wrapper = mount(Config, {
        props: {
          curNetwork,
        },
        global: {
          plugins: [[I18nUtils.i18n, { useScope: 'global' }]],
          directives: {
            tooltip: {
              mounted(_el, binding) {
                if (typeof binding.value === 'string') {
                  tooltips.push(binding.value)
                }
              },
            },
          },
          stubs: {
            AclManager: AclManagerStub,
            AutoComplete: ListInputStub,
            Button: ButtonStub,
            Checkbox: CheckboxStub,
            Dialog: DialogStub,
            Divider: { template: '<hr />' },
            InputGroup: PassThrough,
            InputGroupAddon: PassThrough,
            InputNumber: InputNumberStub,
            InputSwitch: CheckboxStub,
            InputText: InputTextStub,
            MultiSelect: ListInputStub,
            Panel: ToggleablePanelStub,
            Password: PasswordStub,
            SelectButton: SelectButtonStub,
            ToggleButton: ToggleButtonStub,
            UrlListInput: ListInputStub,
          },
        },
      })

      await nextTick()

      const advancedPanel = wrapper.find(`.p-panel[data-header="${advancedHeader}"]`)
      expect(advancedPanel.exists()).toBe(true)

      const toggleButton = advancedPanel.find('.p-panel-toggle-button')
      const contentContainer = advancedPanel.find('.p-panel-content-container')
      expect(toggleButton.exists()).toBe(true)
      expect(contentContainer.exists()).toBe(true)
      expect(toggleButton.attributes('aria-expanded')).toBe('false')
      expect((contentContainer.element as HTMLElement).style.display).toBe('none')

      await toggleButton.trigger('click')
      await nextTick()

      expect(toggleButton.attributes('aria-expanded')).toBe('true')
      expect((contentContainer.element as HTMLElement).style.display).not.toBe('none')
      expect(advancedPanel.find('#dev_name').exists()).toBe(true)
      expect(tooltips.some((text) => text.includes('socks5://user:pass@127.0.0.1:1080'))).toBe(true)

      curNetwork.enable_socks5 = true
      await nextTick()

      const socks5Input = advancedPanel.find('#socks5_port')
      expect(socks5Input.exists()).toBe(true)
      expect(socks5Input.attributes('placeholder')).toBe(expectedPlaceholder)
    },
  )
})
