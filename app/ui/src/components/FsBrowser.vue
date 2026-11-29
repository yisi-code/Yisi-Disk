<script setup lang="ts">
import { computed, nextTick, ref, shallowRef, useId, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useEntryAttributes } from '../composables/useEntryAttributes'
import { useHostErrorText } from '../composables/useHostErrorText'
import { useTreeNavigation } from '../composables/useTreeNavigation'
import { listFiles, toHostError, type FsEntry, type HostError } from '../services/host'
import { isShownBy, type FileFilter } from '../utils/fileFilter'
import { formatBytes } from '../utils/format'

/** 树里的一项：目录项本身，以及它在分区里的路径（一级一项） */
export interface TreeItem {
  /** 行的唯一标识：上级的标识加上它在排好序的目录里的序号，同名、同定位信息的项也不会混 */
  id: string
  entry: FsEntry
  path: string[]
}

interface DirState {
  entries: FsEntry[]
  total: number
  isLoading: boolean
  error: HostError | null
  overwritten: boolean
  truncated: boolean
}

interface EntryRow {
  kind: 'entry'
  id: string
  entry: FsEntry
  depth: number
  parentId: string
  isExpanded: boolean
}

/**
 * 目录末尾的状态行：正在加载、还有更多（滚到这里自动加载）、加载失败、空目录、
 * 有内容但都不符合勾选的显示条件（`hidden` 是没显示的项数）、已被覆盖
 */
interface StatusRow {
  kind: 'status'
  id: string
  dirId: string
  depth: number
  status: 'loading' | 'more' | 'error' | 'empty' | 'filtered' | 'overwritten' | 'truncated'
  hidden: number
}

type TreeRow = EntryRow | StatusRow

const ROOT_ID = 'root'
const ROW_HEIGHT = 28
/** 列表框至少这么多行高；更高时由所在布局拉伸，跟着窗口变 */
const MIN_ROWS = 10
const OVERSCAN = 6
/** 每次向引擎要这么多项 */
const PAGE_SIZE = 1000
const INDENT_PX = 18

const props = defineProps<{
  jobId: string
  partition: number
  /** 列出哪些项，规则见 isShownBy */
  filter: FileFilter
  /** 打开后直接定位到这个文件夹（各级名字，不分大小写）：逐级展开、选中它；不给时停在根目录 */
  revealPath?: string[]
  /** 变了就从根目录重新列（例如扫描后根目录多出「找不到原目录的文件」） */
  reloadKey?: number
}>()
const selected = defineModel<TreeItem | null>('selected', { required: true })
/**
 * 勾选要复制的项，键是行的标识。勾选文件夹时里面的项跟着勾上、不单独记；与所在文件夹不同的才记：
 * 勾选的文件夹里单独取消的记在 `excluded`，取消的文件夹里又单独勾上的记在 `checked`
 */
const checked = defineModel<Map<string, TreeItem>>('checked', { required: true })
const excluded = defineModel<Map<string, TreeItem>>('excluded', { required: true })
const emit = defineEmits<{
  open: [item: TreeItem]
  /** 定位到 revealPath 时，第一级没找到的名字（找到了为 null） */
  revealed: [missing: string | null]
}>()

const { t } = useI18n()
const { formatHostError } = useHostErrorText()
const { attributesLabel } = useEntryAttributes()
const domPrefix = useId()

/** 各目录已加载的内容，键是目录所在行的标识（根目录为 root）；每次更新换一个新 Map */
const dirs = shallowRef(new Map<string, DirState>())
/** 各目录的定位信息与路径，不参与渲染 */
const dirTokens = new Map<string, string | null>()
const dirPaths = new Map<string, string[]>()
const expandedIds = ref(new Set<string>())
/**
 * 定位到的文件夹及其各级上级：不管符不符合勾选都列出，免得「选文件夹找回」选的文件夹里没有已删除的项时
 * 整行看不见（它下面会写明没有符合条件的项）
 */
const pinnedIds = ref(new Set<string>())
/** 换分区或重新打开时作废旧请求 */
let generation = 0

const rows = computed<TreeRow[]>(() => {
  const result: TreeRow[] = []
  appendChildren(result, ROOT_ID, 0)
  return result
})

const {
  activeId,
  activeIndex,
  visibleRows,
  activeDomId,
  domId,
  handleScroll,
  resetScroll,
  moveTo,
  handleNavigationKey,
} = useTreeNavigation(rows, {
  viewportRef: 'viewport',
  rowHeight: ROW_HEIGHT,
  minRows: MIN_ROWS,
  overscan: OVERSCAN,
  domPrefix,
  onMove: (row) => {
    if (row.kind === 'entry') {
      selected.value = toItem(row)
    }
  },
})

watch(
  () => [props.jobId, props.partition, props.reloadKey] as const,
  () => {
    generation += 1
    dirs.value = new Map()
    dirTokens.clear()
    dirPaths.clear()
    dirTokens.set(ROOT_ID, null)
    dirPaths.set(ROOT_ID, [])
    expandedIds.value = new Set()
    pinnedIds.value = new Set()
    activeId.value = null
    resetScroll()
    if (props.revealPath === undefined) {
      void loadMore(ROOT_ID)
    } else {
      void reveal(props.revealPath)
    }
  },
  { immediate: true },
)

// 筛选后看不见的项不再算作勾选，「另存为（N 项）」只数看得见的；随之不起作用的单独取消也去掉（从上往下逐级看）
watch(
  () => props.filter,
  (filter) => {
    const nextChecked = new Map(
      [...checked.value].filter(([, item]) => isShownBy(filter, item.entry)),
    )
    if (nextChecked.size === checked.value.size) {
      return
    }
    const nextExcluded = new Map(excluded.value)
    const ids = [...nextExcluded.keys()].sort((a, b) => a.length - b.length)
    for (const id of ids) {
      if (!checkedIn(nextChecked, nextExcluded, parentOf(id))) {
        nextExcluded.delete(id)
      }
    }
    checked.value = nextChecked
    excluded.value = nextExcluded
  },
  { deep: true },
)

// 「还有更多」的行滚进视野就接着加载下一页
watch(visibleRows, (visible) => {
  for (const { row } of visible) {
    if (row.kind === 'status' && row.status === 'more') {
      void loadMore(row.dirId)
    }
  }
})

function appendChildren(result: TreeRow[], dirId: string, depth: number) {
  const state = dirs.value.get(dirId)
  if (state === undefined) {
    return
  }
  let shown = 0
  state.entries.forEach((entry, index) => {
    const id = `${dirId}/${index}`
    if (!isShown(entry) && !pinnedIds.value.has(id)) {
      return
    }
    shown += 1
    const isExpanded = entry.isDir && expandedIds.value.has(id)
    result.push({ kind: 'entry', id, entry, depth, parentId: dirId, isExpanded })
    if (isExpanded) {
      appendChildren(result, id, depth + 1)
    }
  })
  const status = statusOf(state, shown)
  if (status !== null) {
    const hidden = state.entries.length - shown
    result.push({ kind: 'status', id: `${dirId}/#${status}`, dirId, depth, status, hidden })
  }
}

function isShown(entry: FsEntry): boolean {
  return isShownBy(props.filter, entry)
}

/** 只勾已删除时列出的未删除文件夹：只是通往删除的文件的路，变淡显示 */
function isContextDir(entry: FsEntry): boolean {
  return !entry.deleted && !props.filter.live
}

function statusOf(state: DirState, shown: number): StatusRow['status'] | null {
  if (state.isLoading) {
    return 'loading'
  }
  if (state.error !== null) {
    return 'error'
  }
  if (state.entries.length < state.total) {
    return 'more'
  }
  if (state.overwritten) {
    return 'overwritten'
  }
  if (state.truncated) {
    return 'truncated'
  }
  if (shown > 0) {
    return null
  }
  return state.entries.length > 0 ? 'filtered' : 'empty'
}

/** 加载目录的下一页；正在加载或已经加载完时什么也不做 */
async function loadMore(dirId: string) {
  const current = dirs.value.get(dirId)
  const isComplete =
    current !== undefined && current.error === null && current.entries.length >= current.total
  if (current?.isLoading === true || isComplete) {
    return
  }
  const token = dirTokens.get(dirId)
  if (token === undefined) {
    return
  }
  const before: DirState = current ?? {
    entries: [],
    total: Number.MAX_SAFE_INTEGER,
    isLoading: false,
    error: null,
    overwritten: false,
    truncated: false,
  }
  updateDir(dirId, { ...before, isLoading: true, error: null })
  const requestGeneration = generation
  try {
    const page = await listFiles(props.jobId, props.partition, token, before.entries.length, PAGE_SIZE)
    if (requestGeneration !== generation) {
      return
    }
    updateDir(dirId, {
      entries: before.entries.concat(page.entries.map(withShownName)),
      // 引擎一项也没给时按已加载完处理，免得反复请求
      total: page.entries.length === 0 ? before.entries.length : page.total,
      isLoading: false,
      error: null,
      overwritten: page.overwritten,
      truncated: page.truncated,
    })
  } catch (error) {
    if (requestGeneration === generation) {
      updateDir(dirId, { ...before, isLoading: false, error: toHostError(error) })
    }
  }
}

/** 在目录里找名字为 `name` 的文件夹（不分大小写，不看已删除的），没加载到就接着往下加载；找不到时为 -1 */
async function findDir(dirId: string, name: string): Promise<number> {
  const wanted = name.toLowerCase()
  for (;;) {
    const state = dirs.value.get(dirId)
    const index =
      state?.entries.findIndex(
        (entry) => entry.isDir && !entry.deleted && entry.name.toLowerCase() === wanted,
      ) ?? -1
    const isComplete = state !== undefined && state.entries.length >= state.total
    if (index >= 0 || isComplete || state?.error) {
      return index
    }
    // 这一页正由别处（滚动时的自动加载）在读：等它读完再看
    if (state?.isLoading) {
      await new Promise((resolve) => setTimeout(resolve, 50))
      continue
    }
    const before = state?.entries.length ?? -1
    await loadMore(dirId)
    if (dirs.value.get(dirId)?.entries.length === before) {
      return -1
    }
  }
}

/** 逐级展开到 `path` 并选中最后一级；中间哪一级找不到就停在它的上一级，报告没找到的名字 */
async function reveal(path: string[]) {
  const requestGeneration = generation
  let dirId = ROOT_ID
  let lastId: string | null = null
  await loadMore(ROOT_ID)
  for (const name of path) {
    const index = await findDir(dirId, name)
    if (requestGeneration !== generation) {
      return
    }
    if (index < 0) {
      emit('revealed', name)
      selectRow(lastId)
      return
    }
    const id = `${dirId}/${index}`
    const entry = dirs.value.get(dirId)?.entries[index]
    if (entry === undefined) {
      return
    }
    dirTokens.set(id, entry.file)
    dirPaths.set(id, [...(dirPaths.get(dirId) ?? []), entry.name])
    pinnedIds.value = new Set([...pinnedIds.value, id])
    expandedIds.value = new Set([...expandedIds.value, id])
    await loadMore(id)
    if (requestGeneration !== generation) {
      return
    }
    dirId = id
    lastId = id
  }
  emit('revealed', null)
  selectRow(lastId)
}

/** 选中并滚到这一行（为空时不动） */
function selectRow(id: string | null) {
  if (id !== null) {
    moveTo(rows.value.findIndex((row) => row.id === id))
  }
}

function updateDir(dirId: string, state: DirState) {
  const next = new Map(dirs.value)
  next.set(dirId, state)
  dirs.value = next
}

function toggleDir(row: EntryRow) {
  const next = new Set(expandedIds.value)
  if (next.has(row.id)) {
    next.delete(row.id)
  } else {
    next.add(row.id)
    if (!dirs.value.has(row.id)) {
      dirTokens.set(row.id, row.entry.file)
      dirPaths.set(row.id, itemPath(row))
      void loadMore(row.id)
    }
  }
  expandedIds.value = next
}

function itemPath(row: EntryRow): string[] {
  return [...(dirPaths.get(row.parentId) ?? []), row.entry.name]
}

function toItem(row: EntryRow): TreeItem {
  return { id: row.id, entry: row.entry, path: itemPath(row) }
}

function handleRowClick(row: TreeRow) {
  activeId.value = row.id
  if (row.kind === 'status') {
    if (row.status === 'error') {
      void loadMore(row.dirId)
    }
    return
  }
  selected.value = toItem(row)
  if (row.entry.isDir) {
    toggleDir(row)
  }
}

function handleRowDoubleClick(row: TreeRow) {
  if (row.kind === 'entry' && !row.entry.isDir) {
    emit('open', toItem(row))
  }
}

/** 这一行勾没勾：随所在的文件夹一起勾上的项照样算勾上 */
function isChecked(id: string): boolean {
  return checkedIn(checked.value, excluded.value, id)
}

/** 里面有单独勾选或取消的项：勾选框显示为部分勾选 */
function isPartial(id: string): boolean {
  return hasChoiceBelow(checked.value, id) || hasChoiceBelow(excluded.value, id)
}

/** 随所在的文件夹一起勾上、自己没单独选过的项：提示可以单独取消 */
function checkTitle(row: EntryRow): string | undefined {
  return !checked.value.has(row.id) && isChecked(row.id)
    ? t('partitionFiles.browser.checkInherited')
    : undefined
}

/**
 * 点勾选框：勾选状态由这里定，点完把勾选框改回与状态一致——浏览器自己已经切换过一次，
 * 状态没变（例如部分勾选的文件夹点了变全选）时 Vue 不会再去改它
 */
async function handleCheckClick(event: MouseEvent, row: EntryRow) {
  toggleChecked(row)
  await nextTick()
  const box = event.target as HTMLInputElement
  box.checked = isChecked(row.id)
  box.indeterminate = isPartial(row.id)
}

/**
 * 切换一项：部分勾选的变成全选，其余的反过来；里面原来单独选过的都不再算，跟着它走。
 * 与所在文件夹一致时不单独记，勾选的文件夹里单独取消的记进 excluded
 */
function toggleChecked(row: EntryRow) {
  const target = isPartial(row.id) || !isChecked(row.id)
  const nextChecked = withoutSubtree(checked.value, row.id)
  const nextExcluded = withoutSubtree(excluded.value, row.id)
  if (target !== checkedIn(nextChecked, nextExcluded, parentOf(row.id))) {
    ;(target ? nextChecked : nextExcluded).set(row.id, toItem(row))
  }
  checked.value = nextChecked
  excluded.value = nextExcluded
}

function handleKeydown(event: KeyboardEvent) {
  const current = rows.value[activeIndex.value]
  if (handleNavigationKey(event.key)) {
    event.preventDefault()
    return
  }
  switch (event.key) {
    case 'ArrowRight':
      if (current?.kind === 'entry' && current.entry.isDir) {
        if (current.isExpanded) {
          moveTo(activeIndex.value + 1)
        } else {
          toggleDir(current)
        }
      }
      break
    case 'ArrowLeft':
      if (current?.kind === 'entry' && current.isExpanded) {
        toggleDir(current)
      } else if (current !== undefined) {
        const parentId = current.kind === 'entry' ? current.parentId : current.dirId
        moveTo(rows.value.findIndex((row) => row.id === parentId))
      }
      break
    case 'Enter':
      if (current?.kind === 'entry') {
        if (current.entry.isDir) {
          toggleDir(current)
        } else {
          emit('open', toItem(current))
        }
      } else if (current?.kind === 'status' && current.status === 'error') {
        void loadMore(current.dirId)
      }
      break
    case ' ':
      if (current?.kind === 'entry') {
        toggleChecked(current)
      }
      break
    default:
      return
  }
  event.preventDefault()
}

function statusText(row: StatusRow): string {
  const state = dirs.value.get(row.dirId)
  if (row.status === 'error' && state?.error) {
    return t('partitionFiles.browser.status.error', { reason: formatHostError(state.error) })
  }
  if (row.status === 'more' && state !== undefined) {
    return t('partitionFiles.browser.status.more', { count: state.total - state.entries.length })
  }
  if (row.status === 'filtered') {
    const { live, deleted } = props.filter
    return live || deleted
      ? t('partitionFiles.browser.status.filtered', { count: row.hidden }, row.hidden)
      : t('partitionFiles.browser.status.nothingChecked')
  }
  return t(`partitionFiles.browser.status.${row.status}`)
}

function entryBadge(entry: FsEntry): string | null {
  if (!entry.deleted) {
    return null
  }
  // 从日志找回、日志里只有名字：与 ext 删除时清空位置是同一个状态，原因不同
  return entry.fromLog && entry.state === 'cleared'
    ? t('partitionFiles.state.logNameOnly')
    : t(`partitionFiles.state.${entry.state}`)
}

/** 按 `included`、`left` 两份单独的选择，自己或最近一级选过的上级说了算；都没选过就是没勾 */
function checkedIn(
  included: Map<string, TreeItem>,
  left: Map<string, TreeItem>,
  id: string,
): boolean {
  for (let end = id.length; end > 0; end = id.lastIndexOf('/', end - 1)) {
    const key = id.slice(0, end)
    if (included.has(key)) {
      return true
    }
    if (left.has(key)) {
      return false
    }
  }
  return false
}

function parentOf(id: string): string {
  return id.slice(0, id.lastIndexOf('/'))
}

function hasChoiceBelow(choices: Map<string, TreeItem>, id: string): boolean {
  const prefix = `${id}/`
  for (const key of choices.keys()) {
    if (key.startsWith(prefix)) {
      return true
    }
  }
  return false
}

/** 去掉这一项和它里面的全部单独选择，返回新的 Map */
function withoutSubtree(choices: Map<string, TreeItem>, id: string): Map<string, TreeItem> {
  const prefix = `${id}/`
  return new Map([...choices].filter(([key]) => key !== id && !key.startsWith(prefix)))
}

/** 虚拟目录的名字由界面给出；复制时它也是输出目录里的文件夹名 */
function withShownName(entry: FsEntry): FsEntry {
  return entry.virtualDir === 'orphans' ? { ...entry, name: t('partitionFiles.browser.orphans') } : entry
}
</script>

<template>
  <div class="tree-list">
    <div class="tree-list__toolbar">
      <h3 :id="`${domPrefix}-title`" class="tree-list__title">
        {{ t('partitionFiles.browser.title') }}
      </h3>
      <slot name="tools"></slot>
    </div>
    <div
      ref="viewport"
      class="tree-list__viewport"
      role="tree"
      tabindex="0"
      :aria-labelledby="`${domPrefix}-title`"
      :aria-activedescendant="activeDomId"
      :style="{ minHeight: `${MIN_ROWS * ROW_HEIGHT}px` }"
      @scroll="handleScroll"
      @keydown="handleKeydown"
    >
      <div
        class="tree-list__spacer"
        role="presentation"
        :style="{ height: `${rows.length * ROW_HEIGHT}px` }"
      >
        <div
          v-for="{ row, index } in visibleRows"
          :id="domId(row.id)"
          :key="row.id"
          class="tree-list__row"
          :class="{
            'tree-list__row--active': row.id === activeId,
            'tree-list__row--selected': row.kind === 'entry' && row.id === selected?.id,
            'fs-browser__row--deleted': row.kind === 'entry' && row.entry.deleted,
            'fs-browser__row--context': row.kind === 'entry' && isContextDir(row.entry),
            'fs-browser__row--status': row.kind === 'status',
          }"
          :style="{
            transform: `translateY(${index * ROW_HEIGHT}px)`,
            height: `${ROW_HEIGHT}px`,
            paddingLeft: `${row.depth * INDENT_PX + 8}px`,
          }"
          role="treeitem"
          :aria-level="row.depth + 1"
          :aria-expanded="row.kind === 'entry' && row.entry.isDir ? row.isExpanded : undefined"
          :aria-selected="row.kind === 'entry' ? row.id === selected?.id : undefined"
          @click="handleRowClick(row)"
          @dblclick="handleRowDoubleClick(row)"
        >
          <template v-if="row.kind === 'entry'">
            <input
              class="tree-list__check"
              type="checkbox"
              tabindex="-1"
              :checked="isChecked(row.id)"
              :indeterminate="isPartial(row.id)"
              :title="checkTitle(row)"
              :aria-label="t('partitionFiles.browser.check', { name: row.entry.name })"
              @click.stop="handleCheckClick($event, row)"
            />
            <span class="tree-list__chevron" aria-hidden="true">
              {{ row.entry.isDir ? (row.isExpanded ? '▾' : '▸') : '' }}
            </span>
            <span
              class="tree-list__name"
              :class="{
                'fs-browser__name--dir': row.entry.isDir,
                'fs-browser__name--virtual': row.entry.virtualDir !== null,
              }"
              :title="
                row.entry.nameUncertain
                  ? t('partitionFiles.browser.nameUncertain')
                  : isContextDir(row.entry)
                    ? t('partitionFiles.browser.contextDir')
                    : undefined
              "
            >
              {{ row.entry.name }}
            </span>
            <span
              v-if="entryBadge(row.entry)"
              class="tree-list__badge"
              :class="`fs-browser__badge--${row.entry.state}`"
            >
              {{ entryBadge(row.entry) }}
            </span>
            <span v-if="row.entry.fromLog" class="tree-list__badge fs-browser__badge--log">
              {{ t('partitionFiles.browser.fromLog') }}
            </span>
            <span v-if="attributesLabel(row.entry)" class="tree-list__badge fs-browser__badge--system">
              {{ attributesLabel(row.entry) }}
            </span>
            <span
              v-if="row.entry.unsupported"
              class="tree-list__badge fs-browser__badge--unsupported"
            >
              {{ t(`partitionFiles.unsupported.${row.entry.unsupported}`) }}
            </span>
            <span class="tree-list__size">
              {{ row.entry.isDir ? '' : formatBytes(row.entry.size) }}
            </span>
            <span class="tree-list__time">{{ row.entry.modified ?? '' }}</span>
          </template>
          <span v-else class="fs-browser__status">{{ statusText(row) }}</span>
        </div>
      </div>
    </div>
    <div class="tree-list__footer">
      <p class="tree-list__hint">{{ t('partitionFiles.browser.hint') }}</p>
      <slot name="actions"></slot>
    </div>
  </div>
</template>

<style scoped>

/* 这一列的右边距；其余几何在 wizard.css 的 tree-list__row 里 */
.tree-list__row {
  padding-right: var(--space-sm);
}

.fs-browser__name--dir {
  font-weight: 600;
}

/* 虚拟目录（找不到原目录的文件）不在卷上 */
.fs-browser__name--virtual {
  font-style: italic;
}

/* 已删除：名字划线、变淡，旁边另有文字标签，不只靠颜色区分 */
/* 只勾已删除时列出的未删除文件夹：不加粗、变淡，与删除项、正常项都分得开 */
.fs-browser__row--context .tree-list__name {
  color: var(--color-text-muted);
  font-weight: normal;
}

.fs-browser__row--deleted .tree-list__name {
  color: var(--color-text-muted);
  text-decoration: line-through;
}

.fs-browser__badge--intact {
  color: var(--color-accent);
  border-color: var(--color-accent);
}

.fs-browser__badge--overwritten {
  color: var(--color-danger);
  border-color: var(--color-danger);
}

.fs-browser__badge--cleared {
  color: var(--color-text-muted);
  border-style: dashed;
}

.fs-browser__badge--system {
  color: var(--color-text-muted);
}

.fs-browser__badge--log {
  color: var(--color-text-muted);
  border-style: dotted;
}

.fs-browser__badge--unsupported {
  color: var(--color-text-muted);
  border-style: dashed;
}

.fs-browser__row--status {
  color: var(--color-text-muted);
  font-size: var(--font-size-small);
}

.fs-browser__status {
  padding-left: calc(var(--space-md) + var(--space-md));
}

</style>
