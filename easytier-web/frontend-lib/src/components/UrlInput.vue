<script setup lang="ts">
import { AutoComplete, Button, Dialog, InputNumber, InputText } from 'primevue'
import InputGroup from 'primevue/inputgroup'
import InputGroupAddon from 'primevue/inputgroupaddon'
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import {
    buildEndpointUrl,
    getFallbackEndpointPort,
    normalizeEndpointUrlSuffix,
    parseEndpointUrl,
    supportsEndpointUrlPath,
    supportsEndpointUrlQuery,
    type ParsedEndpointUrl,
} from '../types/network'

const props = defineProps<{
    placeholder?: string
    protos: { [proto: string]: number }
}>()

const { t } = useI18n()
const url = defineModel<string>({ required: true })
const editing = ref(false)
const hostFocused = ref(false)
const pathFocused = ref(false)

const parseUrl = (val: string | null | undefined): ParsedEndpointUrl => {
    return parseEndpointUrl(val, props.protos)
}

const internalValue = ref(parseUrl(url.value))
const defaultHost = '0.0.0.0'

const buildUrlValue = (value: ParsedEndpointUrl, forceDefaultHost = false) => {
    return buildEndpointUrl(value, props.protos, forceDefaultHost, defaultHost)
}

const syncUrlFromInternal = (forceDefaultHost = false) => {
    const nextUrl = buildUrlValue(internalValue.value, forceDefaultHost)
    if (!nextUrl || nextUrl === url.value) {
        return
    }
    url.value = nextUrl
}

const onHostBlur = () => {
    hostFocused.value = false
    syncUrlFromInternal(true)
}

const onHostFocus = () => {
    hostFocused.value = true
}

const onPathFocus = () => {
    pathFocused.value = true
}

const onPathBlur = () => {
    pathFocused.value = false
    internalValue.value.path = normalizeEndpointUrlSuffix(internalValue.value.proto, internalValue.value.path)
    syncUrlFromInternal(false)
}

const onDialogConfirm = () => {
    internalValue.value.path = normalizeEndpointUrlSuffix(internalValue.value.proto, internalValue.value.path)
    syncUrlFromInternal(true)
    editing.value = false
}

const isNoPortProto = computed(() => {
    return props.protos[internalValue.value.proto] === 0
})

const supportsPath = computed(() => {
    return supportsEndpointUrlPath(internalValue.value.proto)
})

const supportsQuery = computed(() => {
    return supportsEndpointUrlQuery(internalValue.value.proto)
})

const supportsSuffix = computed(() => {
    return supportsPath.value || supportsQuery.value
})

const suffixPlaceholder = computed(() => {
    if (supportsPath.value) {
        return '/mypath'
    }
    if (internalValue.value.proto === 'tls-stealth') {
        return '?sni=&alpn=&fallback='
    }
    return '?sni=&stealth=salamander&profile=hybrid-stream'
})

const fallbackPortLabel = computed(() => {
    return String(getFallbackEndpointPort(internalValue.value.proto, props.protos))
})

// Sync from external
watch(() => url.value, (newVal) => {
    if (hostFocused.value || pathFocused.value) {
        return
    }
    const parsed = parseUrl(newVal)
    const internalHost = internalValue.value.host ?? ''
    const sameHost = parsed.host === internalHost || (!internalHost.trim() && parsed.host === defaultHost)
    if (parsed.proto !== internalValue.value.proto ||
        !sameHost ||
        parsed.port !== internalValue.value.port ||
        parsed.path !== internalValue.value.path) {
        internalValue.value = parsed
    }
})

// Sync to external
watch(internalValue, () => {
    syncUrlFromInternal(false)
}, { deep: true })

const protoOptions = computed(() => Object.keys(props.protos))
const filteredProtos = ref<string[]>([])

const searchProtos = (event: { query: string }) => {
    if (!event.query.trim().length) {
        filteredProtos.value = [...protoOptions.value]
    } else {
        filteredProtos.value = protoOptions.value.filter((proto) => {
            return proto.toLowerCase().startsWith(event.query.toLowerCase())
        })
    }
}

const onProtoChange = (newProto: string) => {
    const oldProto = internalValue.value.proto
    const oldDefault = props.protos[oldProto]
    const newDefault = props.protos[newProto]

    if (oldDefault !== undefined && internalValue.value.port === oldDefault && newDefault !== undefined) {
        internalValue.value.port = newDefault
    }
    internalValue.value.proto = newProto
}
</script>

<template>
    <div class="url-input-container w-full min-w-0 overflow-hidden">
        <InputGroup class="url-input-full w-full min-w-0">
            <AutoComplete :model-value="internalValue.proto" :suggestions="filteredProtos" dropdown
                class="max-w-32 proto-autocomplete-in-group" @complete="searchProtos"
                @update:model-value="onProtoChange" />
            <InputText v-model="internalValue.host" :placeholder="placeholder || '0.0.0.0'" class="grow min-w-0"
                @focus="onHostFocus" @blur="onHostBlur" />
            <template v-if="!isNoPortProto">
                <InputGroupAddon>
                    <span style="font-weight: bold">:</span>
                </InputGroupAddon>
                <InputNumber v-model="internalValue.port" :format="false" :min="1" :max="65535" class="max-w-24"
                    :placeholder="fallbackPortLabel" fluid />
            </template>
            <template v-if="supportsSuffix">
                <InputText v-model="internalValue.path" :placeholder="suffixPlaceholder" class="grow min-w-0"
                    @focus="onPathFocus" @blur="onPathBlur" />
            </template>
            <!-- Rendered in both responsive branches; keep action slot content free of side effects and duplicate IDs. -->
            <slot name="actions"></slot>
        </InputGroup>

        <div
            class="url-input-compact flex justify-between items-center p-2 border rounded w-full min-w-0 overflow-hidden">
            <span class="truncate mr-2 min-w-0 flex-1 overflow-hidden">{{ url }}</span>
            <div class="flex items-center shrink-0">
                <Button icon="pi pi-pencil" class="p-button-sm p-button-text" :aria-label="t('web.common.edit')"
                    @click="editing = true" />
                <slot name="actions"></slot>
            </div>
        </div>

        <Dialog v-model:visible="editing" modal :header="placeholder" :style="{ width: '90vw', maxWidth: '500px' }">
            <div class="flex flex-col gap-4 py-4">
                <div class="flex flex-col gap-2">
                    <label>{{ t('tunnel_proto') }}</label>
                    <AutoComplete :model-value="internalValue.proto" :suggestions="filteredProtos" dropdown fluid
                        @complete="searchProtos" @update:model-value="onProtoChange" />
                </div>
                <div class="flex flex-col gap-2">
                    <label>{{ t('web.common.address') || 'Address' }}</label>
                    <InputText v-model="internalValue.host" :placeholder="placeholder || '0.0.0.0'" class="w-full"
                        @focus="onHostFocus" @blur="onHostBlur" />
                </div>
                <div v-if="!isNoPortProto" class="flex flex-col gap-2">
                    <label>{{ t('port') }}</label>
                    <InputNumber v-model="internalValue.port" :format="false" :min="1" :max="65535" class="w-full"
                        :placeholder="fallbackPortLabel" />
                </div>
                <div v-if="supportsSuffix" class="flex flex-col gap-2">
                    <label>{{ supportsPath ? t('path') : t('query_params') }}</label>
                    <InputText v-model="internalValue.path" :placeholder="suffixPlaceholder" class="w-full"
                        @focus="onPathFocus" @blur="onPathBlur" />
                </div>
            </div>
            <template #footer>
                <Button :label="t('web.common.confirm') || 'Done'" icon="pi pi-check" @click="onDialogConfirm"
                    autofocus />
            </template>
        </Dialog>
    </div>
</template>

<style scoped>
.url-input-container {
    container-type: inline-size;
}

.url-input-full {
    display: none;
}

.url-input-compact {
    display: flex;
}

@container (min-width: 400px) {
    .url-input-full {
        display: flex;
    }

    .url-input-compact {
        display: none;
    }
}

.proto-autocomplete-in-group,
.proto-autocomplete-in-group :deep(.p-autocomplete-input),
.proto-autocomplete-in-group :deep(.p-autocomplete-dropdown) {
    border-top-right-radius: 0 !important;
    border-bottom-right-radius: 0 !important;
}

.proto-autocomplete-in-group :deep(.p-autocomplete-dropdown) {
    border-right: 0 !important;
}
</style>
