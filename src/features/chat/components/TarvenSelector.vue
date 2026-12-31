<script setup lang="ts">
import { nextTick, onUnmounted, ref, watch } from 'vue';
import { Plus } from '@lucide/vue';
import {
  isOfficialPresetRule,
  useTarvenStore,
  type TarvenRule,
} from '../../../core/stores/tarvenStore';
import { useOverlayStore } from '../../../core/stores/overlay';
import { useModalHistory } from '../../../core/composables/useModalHistory';

const tarvenStore = useTarvenStore();
const overlayStore = useOverlayStore();
const { registerModal, unregisterModal } = useModalHistory();

const modalId = 'TarvenSelector';
const surfaceRef = ref<HTMLElement | null>(null);

watch(() => tarvenStore.isSelectorOpen, (newVal) => {
  if (newVal) {
    tarvenStore.fetchRules();
    registerModal(modalId, () => {
      tarvenStore.isSelectorOpen = false;
    }, () => surfaceRef.value);
  } else {
    unregisterModal(modalId);
  }
}, { immediate: true });

const close = () => {
  tarvenStore.isSelectorOpen = false;
};

const openEditor = (ruleId?: string) => {
  close();
  void nextTick(() => {
    overlayStore.openTarvenSettings(ruleId);
  });
};

const toggleRuleState = (rule: TarvenRule) => {
  if (!tarvenStore.isRuleApplicableToActiveOwner(rule)) return;
  void tarvenStore.toggleRule(rule.id);
};

onUnmounted(() => unregisterModal(modalId));
</script>

<template>
  <Teleport to="body">
    <!-- 遮罩 -->
    <Transition name="fade">
      <div v-if="tarvenStore.isSelectorOpen" class="vcp-viewport-surface fixed inset-0 bg-black/40 z-sheet" @click="close"
        @touchmove.prevent>
      </div>
    </Transition>

    <!-- 抽屉体 (高颜值磨砂玻璃) -->
    <Transition name="slide-up">
      <div v-if="tarvenStore.isSelectorOpen" ref="surfaceRef" role="dialog" aria-modal="true" aria-label="VCPChatTarven 规则仓"
        v-guide="'tarven-selector'"
        class="vcp-viewport-bottom fixed bottom-0 left-0 right-0 z-sheet bg-white dark:bg-zinc-900 rounded-t-3xl shadow-2xl p-5 flex flex-col border-t border-black/10 dark:border-white/10"
        style="padding-right: calc(var(--vcp-safe-right, 0px) + 1.25rem); padding-bottom: calc(var(--vcp-safe-bottom, 48px) + 12px); padding-left: calc(var(--vcp-safe-left, 0px) + 1.25rem);">
        
        <!-- 拖手线 -->
        <div class="w-10 h-1 bg-black/10 dark:bg-white/15 rounded-full mx-auto mb-4"></div>

        <!-- 头部导航 -->
        <div class="flex items-center justify-between gap-3 mb-4 px-1">
          <div class="flex flex-col min-w-0">
            <span class="text-[10px] font-bold text-zinc-400 tracking-wider leading-none truncate">
              <span class="uppercase tracking-widest">Context System</span>
              <template v-if="tarvenStore.activeOwner"> · {{ tarvenStore.activeOwner.name }}</template>
            </span>
            <span class="text-[17px] font-extrabold text-zinc-800 dark:text-zinc-100 mt-1">VCPChatTarven 规则仓</span>
          </div>
          <!-- 新建规则入口 -->
          <button
            type="button"
            aria-label="新建规则"
            @click="openEditor()"
            class="w-9 h-9 shrink-0 flex items-center justify-center rounded-full bg-black/5 dark:bg-white/5 text-zinc-600 dark:text-zinc-400 active:scale-90 transition-transform"
          >
            <Plus :size="18" :stroke-width="2.4" aria-hidden="true" />
          </button>
        </div>

        <!-- 内容区域 -->
        <div class="flex flex-col max-h-[300px] overflow-y-auto px-1 gap-2 scrollbar-none">
          <template v-if="tarvenStore.rules.length > 0">
            <div v-for="rule in tarvenStore.rules" :key="rule.id"
              class="flex items-center justify-between p-3.5 rounded-2xl bg-zinc-50 dark:bg-zinc-800/40 border border-zinc-100 dark:border-zinc-800 transition-all select-none cursor-pointer active:scale-[0.99]"
              :class="{
                'border-emerald-500/40 dark:border-emerald-500/35 bg-emerald-500/[0.04] dark:bg-emerald-500/[0.02]': rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule),
                'opacity-70': !rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule),
                '!opacity-45': !tarvenStore.isRuleApplicableToActiveOwner(rule),
              }"
              @click="openEditor(rule.id)"
            >
              <div class="flex items-center gap-3 flex-1 min-w-0 pr-4">
                <!-- 预留图标，降级为简洁规则板 -->
                <div class="w-10 h-10 flex items-center justify-center rounded-xl bg-zinc-100 dark:bg-zinc-800 text-zinc-500 shrink-0 transition-colors"
                  :class="{ '!bg-emerald-500/10 !text-emerald-500': rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule) }">
                  <div class="i-heroicons-sparkles text-lg"></div>
                </div>
                <div class="flex flex-col min-w-0">
                  <span class="text-[14px] font-black text-zinc-800 dark:text-zinc-100 truncate transition-colors"
                    :class="{ 'text-emerald-600 dark:text-emerald-400': rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule) }">{{ rule.name }}</span>
                  
                  <!-- 标签化元数据展示（单行不折行，多余胶囊自动覆压裁剪） -->
                  <div class="flex flex-nowrap items-center gap-1.5 mt-1.5 overflow-hidden">
                    <!-- 官方小金胶囊 -->
                    <span v-if="isOfficialPresetRule(rule)"
                      class="px-2 py-0.5 rounded-md text-[9px] font-bold tracking-wider shrink-0 whitespace-nowrap bg-amber-500/12 text-amber-600 dark:text-amber-400 border border-amber-500/30">
                      {{ rule.isCustomized ? '官方·已改' : '官方' }}
                    </span>

                    <!-- 类型标签 -->
                    <span class="px-2 py-0.5 rounded-md text-[9px] font-bold uppercase tracking-wider shrink-0 whitespace-nowrap"
                      :class="{
                        'bg-blue-500/10 text-blue-500 border border-blue-500/20': rule.ruleType === 'system_suffix',
                        'bg-emerald-500/10 text-emerald-500 border border-emerald-500/20': rule.ruleType === 'user_suffix',
                        'bg-orange-500/10 text-orange-500 border border-orange-500/20': rule.ruleType === 'context_inject'
                      }">
                      {{ 
                        rule.ruleType === 'system_suffix' ? '系统提示词' : 
                        rule.ruleType === 'user_suffix' ? '用户消息' : 
                        '上下文注入' 
                      }}
                    </span>

                    <!-- 作用域标签 -->
                    <span class="px-2 py-0.5 rounded-md text-[9px] font-bold bg-zinc-100 dark:bg-zinc-800 text-zinc-500 border border-zinc-200 dark:border-zinc-700 shrink-0 whitespace-nowrap">
                      {{ 
                        rule.scope === 'global' ? '全局' : 
                        rule.scope === 'agent' ? '智能体' : '群组' 
                      }}
                    </span>

                    <!-- 注入专用信息 (角色与深度) -->
                    <span v-if="rule.ruleType === 'context_inject'" 
                      class="px-2 py-0.5 rounded-md text-[9px] font-bold bg-zinc-100 dark:bg-zinc-800 text-zinc-400 border border-zinc-200 dark:border-zinc-700 shrink-0 whitespace-nowrap">
                      {{ rule.role === 'user' ? '用户' : '助手' }} · 深度 {{ rule.depth || 0 }}
                    </span>
                  </div>
                </div>
              </div>

              <!-- iOS 经典优雅 Switch (独立点击热区，作用域不匹配时禁用) -->
              <button
                type="button"
                role="switch"
                :disabled="!tarvenStore.isRuleApplicableToActiveOwner(rule)"
                :aria-disabled="!tarvenStore.isRuleApplicableToActiveOwner(rule)"
                :aria-checked="rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule)"
                :aria-label="`切换规则「${rule.name}」`"
                class="shrink-0 -mr-1.5 p-1.5 bg-transparent border-0 flex items-center justify-center"
                :class="tarvenStore.isRuleApplicableToActiveOwner(rule) ? 'cursor-pointer' : 'cursor-not-allowed pointer-events-none'"
                @click.stop="toggleRuleState(rule)"
              >
                <div class="relative w-[42px] h-[24px] bg-zinc-200 dark:bg-zinc-700 rounded-full transition-colors duration-200"
                  :class="{ '!bg-emerald-500': rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule) }">
                  <div class="absolute top-[2px] left-[2px] w-[20px] h-[20px] bg-white rounded-full shadow-sm transition-transform duration-200"
                    :class="{ 'translate-x-[18px]': rule.isEnabled && tarvenStore.isRuleApplicableToActiveOwner(rule) }">
                  </div>
                </div>
              </button>
            </div>
          </template>

          <template v-else>
            <!-- 缺省状态 -->
            <div class="flex flex-col items-center justify-center py-10 px-4 text-center">
              <div class="w-14 h-14 flex items-center justify-center rounded-full bg-zinc-50 dark:bg-zinc-800/50 text-zinc-400 dark:text-zinc-600 mb-3 border border-zinc-100 dark:border-zinc-800">
                <div class="i-heroicons-sparkles text-2xl"></div>
              </div>
              <span class="text-[14px] font-extrabold text-zinc-700 dark:text-zinc-300">尚未配置任何规则</span>
              <span class="text-[11px] text-zinc-400 dark:text-zinc-500 mt-1 max-w-[200px]">长按扩展菜单，在此处能够开启你的自定义系统设定</span>
              <button @click="openEditor()"
                class="mt-4 px-5 py-2.5 rounded-full bg-blue-500 text-white text-[12px] font-black shadow-sm shadow-blue-500/10 active:scale-95 transition-transform">
                立即添加规则
              </button>
            </div>
          </template>
        </div>

        <!-- 底置关闭按钮 -->
        <button @click="close"
          class="mt-4 py-3 rounded-2xl text-[14px] font-extrabold bg-zinc-100 dark:bg-zinc-800 text-zinc-500 dark:text-zinc-400 active:scale-[0.98] transition-transform flex items-center justify-center">
          完成
        </button>
      </div>
    </Transition>
  </Teleport>
</template>

<style scoped>
.fade-enter-active,
.fade-leave-active {
  transition: opacity 0.25s cubic-bezier(0.16, 1, 0.3, 1);
}
.fade-enter-from,
.fade-leave-to {
  opacity: 0;
}

.slide-up-enter-active,
.slide-up-leave-active {
  transition: transform 0.35s cubic-bezier(0.16, 1, 0.3, 1);
}
.slide-up-enter-from,
.slide-up-leave-to {
  transform: translateY(100%);
}

.scrollbar-none::-webkit-scrollbar {
  display: none;
}
.scrollbar-none {
  scrollbar-width: none;
  -ms-overflow-style: none;
}
</style>
