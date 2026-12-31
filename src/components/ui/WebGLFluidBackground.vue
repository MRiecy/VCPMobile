<script setup lang="ts">
import { ref, onMounted, onUnmounted, watch } from 'vue';
import { useThemeStore } from '../../core/stores/theme';

// 常驻型流体背景宿主（空间换时间设计）：
// - 挂载后经 requestIdleCallback 预热：创建 WebGL 上下文并完成着色器编译
//  （KHR_parallel_shader_compile 可用时全程异步轮询，绝不阻塞主线程），
//   编译产物之后永久持有，About 页打开即热；
// - setActive(true/false) 控制 rAF 渲染循环与交互监听，About 页关闭即停，空闲零 GPU 开销；
// - 冷路径（预热未完成就打开 About）：主题化 CSS 极光渐变兜底，首帧绘制完成后画布交叉淡入，
//   用户全程看不到黑屏或动画冻结。
const props = withDefaults(
  defineProps<{
    /** 挂载后自动进入激活态（独立全屏页使用；设置页仍通过 ref.setActive 控制） */
    autoActive?: boolean;
    /** 延迟多久开始 WebGL 预热（ms），用于让进场过渡动画先零卡顿完成，再交叉淡入实景流体 */
    warmDelayMs?: number;
    /** 光斑布局：top 为关于页顶部极光带，ambient 为全屏对角慢流极光 */
    layout?: 'top' | 'ambient';
  }>(),
  {
    autoActive: false,
    warmDelayMs: 0,
    layout: 'top',
  },
);

const themeStore = useThemeStore();
const hostRef = ref<HTMLElement | null>(null);
const canvasRef = ref<HTMLCanvasElement | null>(null);

/** 着色器编译链接完成，随时可以开始渲染 */
const ready = ref(false);
/** 激活后已绘制至少一帧 —— 驱动画布从兜底渐变上交叉淡入 */
const firstFrame = ref(false);

let gl: WebGLRenderingContext | null = null;
let program: WebGLProgram | null = null;
let vertexShader: WebGLShader | null = null;
let fragmentShader: WebGLShader | null = null;
let positionBuffer: WebGLBuffer | null = null;
let animationFrameId = 0;
let startTime = 0;
let resizeObserver: ResizeObserver | null = null;
let active = false;
let warmStarted = false;
let disposed = false;
let warmDelayTimer: ReturnType<typeof setTimeout> | null = null;
let idleWarmHandle: number | null = null;
let idleWarmFallbackTimer: ReturnType<typeof setTimeout> | null = null;

// WebGL uniform locations
let uResolutionLoc: WebGLUniformLocation | null = null;
let uTimeLoc: WebGLUniformLocation | null = null;
let uMouseLoc: WebGLUniformLocation | null = null;
let uActiveLoc: WebGLUniformLocation | null = null;
let uIsDarkLoc: WebGLUniformLocation | null = null;
let uAmbientLoc: WebGLUniformLocation | null = null;
let uPulsesLoc: WebGLUniformLocation | null = null;

// Physics and interaction state
const mousePos = { x: 0.5, y: 0.5 };
const targetMousePos = { x: 0.5, y: 0.5 };
let activeValue = 0.0;
let targetActiveValue = 0.0;

// 6 槽独立涟漪环形缓冲：快速连点各自扩散叠加，绝不互相覆盖
const MAX_PULSES = 6;
const pulses = Array.from({ length: MAX_PULSES }, () => ({
  x: 0.5,
  y: 0.5,
  startedAt: -10_000,
  strength: 0.0,
}));
const pulseUniformData = new Float32Array(MAX_PULSES * 4);
let nextPulseSlot = 0;

// Vertex Shader: Renders a screen-filling quad
const vsSource = `
  attribute vec2 position;
  void main() {
    gl_Position = vec4(position, 0.0, 1.0);
  }
`;

// Fragment Shader: Horizontally spread Width-Normalized Anisotropic Gaussian Aurora Ribbon
const fsSource = `
  precision highp float;
  uniform vec2 u_resolution;
  uniform float u_time;
  uniform vec2 u_mouse;
  uniform float u_active;
  uniform float u_is_dark;
  uniform float u_ambient;
  // 6 槽独立涟漪：xy = 点击归一化坐标, z = 扩散秒数, w = 强度(0=空闲)
  uniform vec4 u_pulses[6];

  // Anisotropic Gaussian weight calculation in Width-Normalized space
  // Ensures extreme horizontal blur and strict vertical containment
  float anisotropic_gaussian(vec2 uv_diff, float aspect, float sigma_x, float sigma_y) {
    float dx = uv_diff.x;
    float dy = uv_diff.y * aspect;
    return exp(-0.5 * ( (dx * dx) / (sigma_x * sigma_x) + (dy * dy) / (sigma_y * sigma_y) ));
  }

  // Width-Normalized Isotropic Repulsion + Multi-Pulse Swirl physics (100% resolution invariant)
  vec2 repel(vec2 p, vec2 mouse, float active, float aspect, float ambient) {
    vec2 aspect_p = vec2(p.x, p.y * aspect);
    vec2 aspect_mouse = vec2(mouse.x, mouse.y * aspect);
    vec2 to_p = aspect_p - aspect_mouse;
    float dist = length(to_p);

    float radius = mix(0.25, 0.36, ambient);
    float push_amp = mix(0.15, 0.36, ambient);
    float force = push_amp * active * exp(-(dist * dist) / (radius * radius));
    if (dist > 0.001) {
      vec2 dir = to_p / dist;
      vec2 tang = vec2(-dir.y, dir.x);
      aspect_p += dir * force + tang * force * (0.28 * ambient);
    }

    // Independent multi-tap shockwave impulses: each tap scatters orbs without cancelling previous ones
    if (ambient > 0.5) {
      for (int i = 0; i < 6; i++) {
        vec4 pl = u_pulses[i];
        if (pl.w > 0.001) {
          float env = pl.w * exp(-pl.z * 1.85);
          vec2 aspect_pulse = vec2(pl.x, pl.y * aspect);
          vec2 from_pulse = aspect_p - aspect_pulse;
          float p_dist = length(from_pulse);
          float burst = 0.38 * env * exp(-(p_dist * p_dist) / (0.50 * 0.50));
          if (p_dist > 0.001) {
            vec2 p_dir = from_pulse / p_dist;
            vec2 p_tang = vec2(-p_dir.y, p_dir.x);
            aspect_p += p_dir * burst + p_tang * burst * 0.40;
          }
        }
      }
    }

    return vec2(aspect_p.x, aspect_p.y / aspect);
  }

  void main() {
    vec2 raw_uv = gl_FragCoord.xy / u_resolution.xy;
    float aspect = u_resolution.y / u_resolution.x;

    // Accumulate all 6 independent expanding shockwave rings (ambient mode)
    float max_pulse_env = 0.0;
    vec2 ripple_disp = vec2(0.0);
    float ring_caustic = 0.0;
    if (u_ambient > 0.5) {
      for (int i = 0; i < 6; i++) {
        vec4 pl = u_pulses[i];
        if (pl.w > 0.001) {
          float env = pl.w * exp(-pl.z * 1.85);
          max_pulse_env = max(max_pulse_env, env);
          vec2 d_pulse = vec2(raw_uv.x - pl.x, (raw_uv.y - pl.y) * aspect);
          float p_dist = length(d_pulse);
          float wave_r = pl.z * 1.18;
          float band = (p_dist - wave_r) / 0.125;
          float ring = exp(-(band * band));
          if (p_dist > 0.001) {
            vec2 p_dir = d_pulse / p_dist;
            float disp = ring * sin((p_dist - wave_r) * 28.0) * 0.062 * env;
            ripple_disp += vec2(p_dir.x, p_dir.y / aspect) * disp;
          }
          ring_caustic += ring * env;
        }
      }
    }

    // 1. Domain Warping for fluid Aerogel refraction
    vec2 warped_uv = raw_uv;
    float warp_base = mix(0.012, 0.026, u_ambient);
    float warp_active = mix(0.022, 0.056, u_ambient);
    float warp_strength = mix(warp_base, warp_active, max(u_active, max_pulse_env));
    float flow_t = u_time * mix(1.0, 1.55, u_ambient);
    warped_uv.x += sin(warped_uv.y * 12.0 + flow_t * 0.95) * warp_strength
                 + cos(warped_uv.x * 7.0 - flow_t * 0.62) * (warp_strength * 0.45 * u_ambient);
    warped_uv.y += cos(warped_uv.x * 11.0 + flow_t * 0.82) * warp_strength
                 + sin(warped_uv.y * 8.0 + flow_t * 0.58) * (warp_strength * 0.45 * u_ambient);
    warped_uv += ripple_disp;

    vec2 mouse_p = u_mouse;

    // 2. Basic trigonometric orbits (normalized 0..1 workspace)
    vec2 top_p1 = vec2(0.18, 0.81) + vec2(sin(u_time * 0.92) * 0.08, cos(u_time * 0.68) * 0.04);
    vec2 top_p2 = vec2(0.82, 0.77) + vec2(cos(u_time * 0.68) * 0.08, sin(u_time * 0.91) * 0.06);
    vec2 top_p3 = vec2(0.36, 0.72) + vec2(sin(u_time * 0.55) * 0.06, cos(u_time * 1.06) * 0.03);
    vec2 top_p4 = vec2(0.64, 0.82) + vec2(cos(u_time * 0.85) * 0.07, sin(u_time * 0.65) * 0.05);

    // Ambient full-screen dynamic flow (lively sweeping silk orbits across viewport)
    vec2 amb_p1 = vec2(0.18, 0.84) + vec2(sin(u_time * 1.18) * 0.22, cos(u_time * 0.94) * 0.14);
    vec2 amb_p2 = vec2(0.84, 0.24) + vec2(cos(u_time * 1.02) * 0.22, sin(u_time * 1.26) * 0.16);
    vec2 amb_p3 = vec2(0.76, 0.74) + vec2(sin(u_time * 0.88 + 1.2) * 0.20, cos(u_time * 1.32) * 0.14);
    vec2 amb_p4 = vec2(0.24, 0.30) + vec2(cos(u_time * 1.12 + 0.7) * 0.20, sin(u_time * 0.92) * 0.15);

    vec2 p1 = mix(top_p1, amb_p1, u_ambient);
    vec2 p2 = mix(top_p2, amb_p2, u_ambient);
    vec2 p3 = mix(top_p3, amb_p3, u_ambient);
    vec2 p4 = mix(top_p4, amb_p4, u_ambient);

    // 3. Isotropic Repulsion + Multi-Tap Impulse physics (Width-Normalized)
    p1 = repel(p1, mouse_p, u_active, aspect, u_ambient);
    p2 = repel(p2, mouse_p, u_active, aspect, u_ambient);
    p3 = repel(p3, mouse_p, u_active, aspect, u_ambient);
    p4 = repel(p4, mouse_p, u_active, aspect, u_ambient);

    // 4. Compute Anisotropic Gaussian weights using warped coordinates
    float sy_scale = mix(1.0, 2.25, u_ambient);
    float sx_scale = mix(1.0, 1.18, u_ambient);
    float w1 = anisotropic_gaussian(warped_uv - p1, aspect, 0.48 * sx_scale, 0.18 * sy_scale);
    float w2 = anisotropic_gaussian(warped_uv - p2, aspect, 0.55 * sx_scale, 0.22 * sy_scale);
    float w3 = anisotropic_gaussian(warped_uv - p3, aspect, 0.45 * sx_scale, 0.17 * sy_scale);
    float w4 = anisotropic_gaussian(warped_uv - p4, aspect, 0.58 * sx_scale, 0.20 * sy_scale);

    // Brand Fluid Colors definition
    vec3 col_cyan = vec3(0.0, 0.88, 1.0);
    vec3 col_magenta = vec3(1.0, 0.20, 0.45);
    vec3 col_violet = vec3(0.66, 0.33, 0.97);
    vec3 col_blue = vec3(0.11, 0.30, 0.85);

    // 5. Blend background depending on Light/Dark active mode
    vec3 bg_light = vec3(0.97, 0.98, 0.99); // #f8fafc slate-50
    vec3 bg_dark = mix(vec3(0.06, 0.09, 0.16), vec3(0.035, 0.047, 0.086), u_ambient);
    vec3 base_bg = mix(bg_light, bg_dark, u_is_dark);

    // Vignette mask calculated using warped UV to follow fluid flow borders
    vec2 center_uv = warped_uv - vec2(0.5);
    float vignette = mix(smoothstep(0.72, 0.15, length(center_uv)), smoothstep(0.98, 0.20, length(center_uv)), u_ambient);

    // 6. Gaseous Optical Layering Blending (正向气态逐层光学叠染)
    float amb_gain = mix(1.0, 0.84, u_ambient);
    float intensity_cyan = mix(0.38, 0.48, u_is_dark) * amb_gain;
    float intensity_magenta = mix(0.35, 0.45, u_is_dark) * amb_gain;
    float intensity_violet = mix(0.36, 0.46, u_is_dark) * amb_gain;
    float intensity_blue = mix(0.40, 0.52, u_is_dark) * amb_gain;

    vec3 color = base_bg;
    color = mix(color, col_cyan, w1 * intensity_cyan * vignette);
    color = mix(color, col_violet, w3 * intensity_violet * vignette);
    color = mix(color, col_blue, w4 * intensity_blue * vignette);
    color = mix(color, col_magenta, w2 * intensity_magenta * vignette);

    // Subtle luminous caustic sheen along the expanding tap ripple wavefronts
    if (ring_caustic > 0.002) {
      vec3 ripple_col = mix(vec3(0.16, 0.52, 1.0), vec3(0.42, 0.94, 1.0), u_is_dark);
      color = mix(color, ripple_col, clamp(ring_caustic * mix(0.18, 0.30, u_is_dark), 0.0, 0.48));
    }

    gl_FragColor = vec4(color, 1.0);
  }
`;

const createShader = (gl: WebGLRenderingContext, type: number, source: string): WebGLShader | null => {
  const shader = gl.createShader(type);
  if (!shader) return null;
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    console.error('[WebGLShader] Shader compile error:', gl.getShaderInfoLog(shader));
    gl.deleteShader(shader);
    return null;
  }
  return shader;
};

/** 链接完成后的收尾：建立顶点缓冲与 uniform 定位，标记就绪并按需启动渲染循环 */
const finishLink = () => {
  if (!gl || !program) return;
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    console.error('[WebGL] Link error:', gl.getProgramInfoLog(program));
    return;
  }

  gl.useProgram(program);

  // Position Buffer (covering full NDC viewport space)
  const vertices = new Float32Array([
    -1.0, -1.0,
     1.0, -1.0,
    -1.0,  1.0,
    -1.0,  1.0,
     1.0, -1.0,
     1.0,  1.0,
  ]);

  positionBuffer = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, positionBuffer);
  gl.bufferData(gl.ARRAY_BUFFER, vertices, gl.STATIC_DRAW);

  const positionLoc = gl.getAttribLocation(program, 'position');
  gl.enableVertexAttribArray(positionLoc);
  gl.vertexAttribPointer(positionLoc, 2, gl.FLOAT, false, 0, 0);

  // Uniform locations
  uResolutionLoc = gl.getUniformLocation(program, 'u_resolution');
  uTimeLoc = gl.getUniformLocation(program, 'u_time');
  uMouseLoc = gl.getUniformLocation(program, 'u_mouse');
  uActiveLoc = gl.getUniformLocation(program, 'u_active');
  uIsDarkLoc = gl.getUniformLocation(program, 'u_is_dark');
  uAmbientLoc = gl.getUniformLocation(program, 'u_ambient');
  uPulsesLoc = gl.getUniformLocation(program, 'u_pulses');

  startTime = performance.now();
  ready.value = true;
  if (active && !document.hidden) {
    resizeToHost();
    startLoop();
  }
};

/**
 * 预热（幂等）：创建 WebGL 上下文并编译链接着色器，但不启动渲染循环。
 * KHR_parallel_shader_compile 可用时异步轮询编译完成状态，主线程零阻塞；
 * 不可用时退化为同步等待——但 warm 只在空闲或进场过渡窗口后调用，不卡进场动画。
 */
const warm = () => {
  if (warmStarted || disposed) return;
  warmStarted = true;

  const canvas = canvasRef.value;
  if (!canvas) return;

  gl = canvas.getContext('webgl', {
    alpha: false,
    antialias: false, // 程序化全屏 quad 无几何边缘，MSAA 纯属浪费上下文创建开销
    depth: false,
    stencil: false,
    powerPreference: 'default', // 环境光背景无需强制高性能 GPU 档位
  });

  if (!gl) {
    console.warn('[WebGL] WebGL context is not supported, falling back.');
    return;
  }

  vertexShader = createShader(gl, gl.VERTEX_SHADER, vsSource);
  fragmentShader = createShader(gl, gl.FRAGMENT_SHADER, fsSource);
  if (!vertexShader || !fragmentShader) return;

  program = gl.createProgram();
  if (!program) return;

  gl.attachShader(program, vertexShader);
  gl.attachShader(program, fragmentShader);
  gl.linkProgram(program);

  const parallelExt = gl.getExtension('KHR_parallel_shader_compile');
  if (parallelExt) {
    const poll = () => {
      if (disposed || !gl || !program) return;
      if (gl.getProgramParameter(program, parallelExt.COMPLETION_STATUS_KHR)) {
        finishLink();
      } else {
        requestAnimationFrame(poll);
      }
    };
    requestAnimationFrame(poll);
  } else {
    finishLink();
  }
};

const renderLoop = () => {
  if (!gl || !program || !active) return;

  const canvas = canvasRef.value;
  if (!canvas) return;

  const now = performance.now();

  // Smooth Interpolation of physical interactions (fast response on touch, silky slow wake decay)
  const isAmbient = props.layout === 'ambient';
  mousePos.x += (targetMousePos.x - mousePos.x) * (isAmbient ? 0.22 : 0.15);
  mousePos.y += (targetMousePos.y - mousePos.y) * (isAmbient ? 0.22 : 0.15);
  const activeLerp = targetActiveValue > activeValue ? (isAmbient ? 0.28 : 0.12) : (isAmbient ? 0.055 : 0.12);
  activeValue += (targetActiveValue - activeValue) * activeLerp;

  for (let i = 0; i < MAX_PULSES; i += 1) {
    const pl = pulses[i];
    const age = Math.max(0.0, (now - pl.startedAt) / 1000.0);
    if (pl.strength > 0 && age > 2.6) {
      pl.strength = 0.0;
    }
    const offset = i * 4;
    pulseUniformData[offset] = pl.x;
    pulseUniformData[offset + 1] = pl.y;
    pulseUniformData[offset + 2] = age;
    pulseUniformData[offset + 3] = pl.strength;
  }

  // Clear & Setup uniforms
  gl.clearColor(0.0, 0.0, 0.0, 1.0);
  gl.clear(gl.COLOR_BUFFER_BIT);

  gl.useProgram(program);

  // Upload uniform parameters to GPU
  gl.uniform2f(uResolutionLoc, canvas.width, canvas.height);
  gl.uniform1f(uTimeLoc, (now - startTime) / 1000.0);
  gl.uniform2f(uMouseLoc, mousePos.x, mousePos.y);
  gl.uniform1f(uActiveLoc, activeValue);
  gl.uniform1f(uIsDarkLoc, themeStore.isDarkResolved ? 1.0 : 0.0);
  gl.uniform1f(uAmbientLoc, isAmbient ? 1.0 : 0.0);
  gl.uniform4fv(uPulsesLoc, pulseUniformData);

  // Draw full viewport quad
  gl.drawArrays(gl.TRIANGLES, 0, 6);
  if (!firstFrame.value) firstFrame.value = true;

  animationFrameId = requestAnimationFrame(renderLoop);
};

const startLoop = () => {
  if (animationFrameId) return;
  animationFrameId = requestAnimationFrame(renderLoop);
};

const stopLoop = () => {
  if (animationFrameId) {
    cancelAnimationFrame(animationFrameId);
    animationFrameId = 0;
  }
};

/** 按宿主实际尺寸重设画布分辨率；v-show 隐藏期间尺寸为 0，跳过等待下次激活 */
const resizeToHost = () => {
  const canvas = canvasRef.value;
  const host = hostRef.value;
  if (!canvas || !host) return;
  const rect = host.getBoundingClientRect();
  if (rect.width < 2 || rect.height < 2) return;
  // 极光为低频模糊内容，DPR 1.5 完全无法感知差异，却省去约 44% 的片元开销
  const dpr = Math.min(window.devicePixelRatio || 1, 1.5);
  canvas.width = Math.floor(rect.width * dpr);
  canvas.height = Math.floor(rect.height * dpr);
  if (gl) {
    gl.viewport(0, 0, canvas.width, canvas.height);
  }
};

// Input event tracking helpers
const extractNormalizedPoint = (e: Event): { x: number; y: number } | null => {
  const canvas = canvasRef.value;
  if (!canvas) return null;

  const rect = canvas.getBoundingClientRect();
  if (rect.width < 1 || rect.height < 1) return null;

  let clientX: number;
  let clientY: number;

  if (window.TouchEvent && e instanceof TouchEvent) {
    if (e.touches.length === 0) return null;
    clientX = e.touches[0].clientX;
    clientY = e.touches[0].clientY;
  } else if (e instanceof MouseEvent) {
    clientX = e.clientX;
    clientY = e.clientY;
  } else {
    return null;
  }

  return {
    x: Math.max(0.0, Math.min(1.0, (clientX - rect.left) / rect.width)),
    y: Math.max(0.0, Math.min(1.0, 1.0 - (clientY - rect.top) / rect.height)),
  };
};

const isInteractiveControl = (target: EventTarget | null): boolean =>
  target instanceof Element
  && target.closest('input, button, a, label, textarea, select, [data-fluid-ignore]') !== null;

const trackInteraction = (e: Event) => {
  const point = extractNormalizedPoint(e);
  if (!point) return;

  targetMousePos.x = point.x;
  targetMousePos.y = point.y;
  targetActiveValue = 1.0; // Trigger physical warp force
};

const handlePressStart = (e: Event) => {
  const point = extractNormalizedPoint(e);
  if (!point) return;

  targetMousePos.x = point.x;
  targetMousePos.y = point.y;
  targetActiveValue = 1.0;

  // 在背景空白区域点击时写入 6 槽环形缓冲，多道涟漪独立扩散叠加不互盖
  if (props.layout === 'ambient' && !isInteractiveControl(e.target)) {
    const slot = pulses[nextPulseSlot];
    nextPulseSlot = (nextPulseSlot + 1) % MAX_PULSES;
    slot.x = point.x;
    slot.y = point.y;
    slot.startedAt = performance.now();
    slot.strength = 1.0;
    // 瞬间抬升 activeValue，避免短按 60ms 内还没起势就被松手衰减掉
    activeValue = Math.max(activeValue, 0.72);
  }
};

const releaseInteraction = () => {
  targetActiveValue = 0.0; // Slowly decay warp force
};

let boundParent: HTMLElement | null = null;

// 交互监听挂在宿主父元素上（宿主自身 pointer-events:none，事件从内容层冒泡上来）。
// 仅激活期间持有监听，避免常驻监听整个设置页。
const bindInteraction = () => {
  const parent = hostRef.value?.parentElement;
  if (!parent || boundParent === parent) return;
  boundParent = parent;
  parent.addEventListener('mousemove', trackInteraction);
  parent.addEventListener('mouseleave', releaseInteraction);
  parent.addEventListener('touchmove', trackInteraction, { passive: true });
  parent.addEventListener('touchend', releaseInteraction);
  parent.addEventListener('touchcancel', releaseInteraction);
  parent.addEventListener('mousedown', handlePressStart);
  parent.addEventListener('touchstart', handlePressStart, { passive: true });
};

const unbindInteraction = () => {
  if (!boundParent) return;
  boundParent.removeEventListener('mousemove', trackInteraction);
  boundParent.removeEventListener('mouseleave', releaseInteraction);
  boundParent.removeEventListener('touchmove', trackInteraction);
  boundParent.removeEventListener('touchend', releaseInteraction);
  boundParent.removeEventListener('touchcancel', releaseInteraction);
  boundParent.removeEventListener('mousedown', handlePressStart);
  boundParent.removeEventListener('touchstart', handlePressStart);
  boundParent = null;
};

// Android WebView 在内存压力下可能销毁 GPU 上下文：拦截丢失事件并标记未就绪，恢复后重新预热
const handleContextLost = (e: Event) => {
  e.preventDefault();
  stopLoop();
  ready.value = false;
  firstFrame.value = false;
  warmStarted = false;
  gl = null;
  program = null;
  vertexShader = null;
  fragmentShader = null;
  positionBuffer = null;
};

const handleContextRestored = () => {
  if (!disposed) warm();
};

const handleVisibilityChange = () => {
  if (document.hidden) {
    stopLoop();
  } else if (active && ready.value) {
    resizeToHost();
    startLoop();
  }
};

const clearScheduledWarm = () => {
  if (warmDelayTimer !== null) {
    clearTimeout(warmDelayTimer);
    warmDelayTimer = null;
  }
  if (idleWarmHandle !== null) {
    (window as Window & { cancelIdleCallback?: (id: number) => void }).cancelIdleCallback?.(idleWarmHandle);
    idleWarmHandle = null;
  }
  if (idleWarmFallbackTimer !== null) {
    clearTimeout(idleWarmFallbackTimer);
    idleWarmFallbackTimer = null;
  }
};

/**
 * 激活/停用渲染循环。激活时若尚未预热（冷路径）立即触发预热——
 * 并行编译扩展保证这不会阻塞主线程，兜底渐变遮住编译窗口。
 */
const setActive = (value: boolean) => {
  if (value === active) return;
  active = value;
  if (value) {
    if (!ready.value && !warmStarted) {
      if (props.warmDelayMs > 0) {
        clearScheduledWarm();
        warmDelayTimer = setTimeout(() => {
          warmDelayTimer = null;
          if (!disposed && active) warm();
        }, props.warmDelayMs);
      } else {
        warm();
      }
    }
    bindInteraction();
    // v-show 刚切为可见时宿主尺寸尚未布局，顺延一帧再测量
    requestAnimationFrame(() => {
      if (disposed || !active) return;
      resizeToHost();
      if (ready.value && !document.hidden) startLoop();
    });
  } else {
    clearScheduledWarm();
    stopLoop();
    unbindInteraction();
  }
};

defineExpose({ setActive, warm });

onMounted(() => {
  const canvas = canvasRef.value;
  const host = hostRef.value;
  if (!canvas || !host) return;

  canvas.addEventListener('webglcontextlost', handleContextLost);
  canvas.addEventListener('webglcontextrestored', handleContextRestored);
  document.addEventListener('visibilitychange', handleVisibilityChange);

  resizeObserver = new ResizeObserver(() => {
    if (active) resizeToHost();
  });
  resizeObserver.observe(host);

  if (props.autoActive) {
    setActive(true);
    return;
  }

  // 空闲预热：着色器编译产物常驻内存，About 页打开即热（空间换时间）。
  // 与 theme.ts initTheme 的空闲加载模式同构。
  const win = window as Window & {
    requestIdleCallback?: (cb: () => void) => number;
  };
  if (win.requestIdleCallback) {
    idleWarmHandle = win.requestIdleCallback(() => {
      idleWarmHandle = null;
      warm();
    });
  } else {
    idleWarmFallbackTimer = setTimeout(() => {
      idleWarmFallbackTimer = null;
      warm();
    }, 800);
  }
});

onUnmounted(() => {
  disposed = true;
  clearScheduledWarm();
  stopLoop();
  unbindInteraction();
  document.removeEventListener('visibilitychange', handleVisibilityChange);

  if (resizeObserver) {
    resizeObserver.disconnect();
    resizeObserver = null;
  }

  const canvas = canvasRef.value;
  if (canvas) {
    canvas.removeEventListener('webglcontextlost', handleContextLost);
    canvas.removeEventListener('webglcontextrestored', handleContextRestored);
  }

  if (gl) {
    if (positionBuffer) gl.deleteBuffer(positionBuffer);
    if (vertexShader) gl.deleteShader(vertexShader);
    if (fragmentShader) gl.deleteShader(fragmentShader);
    if (program) gl.deleteProgram(program);
    gl.getExtension('WEBGL_lose_context')?.loseContext();
  }

  gl = null;
  program = null;
  vertexShader = null;
  fragmentShader = null;
  positionBuffer = null;
});

// 编译完成时若已处于激活态（冷路径），立即开始渲染
watch(ready, (isReady) => {
  if (isReady && active) {
    resizeToHost();
    startLoop();
  }
});

// Proactively update dark mode value inside running loop when theme changes
watch(() => themeStore.isDarkResolved, (isDark) => {
  if (gl && program && uIsDarkLoc) {
    gl.useProgram(program);
    gl.uniform1f(uIsDarkLoc, isDark ? 1.0 : 0.0);
  }
});
</script>

<template>
  <div ref="hostRef" class="fluid-host absolute inset-0 overflow-hidden pointer-events-none">
    <!-- 冷路径兜底：主题化 CSS 极光渐变（轨道坐标与着色器一致），首帧就绪后被画布覆盖 -->
    <div
      class="fluid-fallback absolute inset-0"
      :class="[
        themeStore.isDarkResolved ? '' : 'fluid-fallback-light',
        props.layout === 'ambient' ? 'fluid-fallback-ambient' : '',
      ]"
    />
    <canvas
      ref="canvasRef"
      class="absolute inset-0 w-full h-full block transition-opacity duration-700"
      :style="{ opacity: firstFrame ? 1 : 0 }"
    />
    <!-- 电影级胶片噪点层：与画布同处一个合成上下文，mix-blend 直接作用于流体画面 -->
    <div
      class="noise-overlay absolute inset-0 pointer-events-none overflow-hidden"
      :class="themeStore.isDarkResolved ? '' : 'light-mode-noise'"
    />
  </div>
</template>

<style scoped>
/* 兜底渐变：近似着色器中四个高斯光团的静态快照，仅在预热未完成的冷路径短暂可见 */
.fluid-fallback {
  background-color: #0f172a;
  background-image:
    radial-gradient(65% 45% at 18% 80%, rgba(0, 224, 255, 0.32), transparent 72%),
    radial-gradient(60% 45% at 82% 76%, rgba(255, 51, 109, 0.28), transparent 72%),
    radial-gradient(55% 40% at 38% 72%, rgba(168, 85, 247, 0.3), transparent 72%),
    radial-gradient(60% 42% at 64% 82%, rgba(29, 78, 216, 0.34), transparent 72%);
}

.fluid-fallback-light {
  background-color: #f8fafc;
  background-image:
    radial-gradient(65% 45% at 18% 80%, rgba(0, 224, 255, 0.22), transparent 72%),
    radial-gradient(60% 45% at 82% 76%, rgba(255, 51, 109, 0.18), transparent 72%),
    radial-gradient(55% 40% at 38% 72%, rgba(168, 85, 247, 0.2), transparent 72%),
    radial-gradient(60% 42% at 64% 82%, rgba(29, 78, 216, 0.2), transparent 72%);
}

.fluid-fallback-ambient {
  background-color: #090c16;
  background-image:
    radial-gradient(75% 55% at 16% 14%, rgba(0, 224, 255, 0.28), transparent 72%),
    radial-gradient(70% 55% at 86% 78%, rgba(255, 51, 109, 0.24), transparent 72%),
    radial-gradient(65% 50% at 76% 28%, rgba(168, 85, 247, 0.25), transparent 72%),
    radial-gradient(70% 55% at 24% 72%, rgba(29, 78, 216, 0.28), transparent 72%);
}

.fluid-fallback-ambient.fluid-fallback-light {
  background-color: #f8fafc;
  background-image:
    radial-gradient(75% 55% at 16% 14%, rgba(0, 224, 255, 0.18), transparent 72%),
    radial-gradient(70% 55% at 86% 78%, rgba(255, 51, 109, 0.14), transparent 72%),
    radial-gradient(65% 50% at 76% 28%, rgba(168, 85, 247, 0.16), transparent 72%),
    radial-gradient(70% 55% at 24% 72%, rgba(29, 78, 216, 0.16), transparent 72%);
}

/* 胶片颗粒噪点层，使用 0KB 纯 SVG 分形噪声物理抹除大渐变色带 */
.noise-overlay {
  opacity: 0.06; /* 从 0.045 提升至 0.06，增强像素打散强度以抵抗物理干涉，颗粒质感更细腻高级 */
  mix-blend-mode: overlay;
  background-image: url("data:image/svg+xml,%3Csvg viewBox='0 0 200 200' xmlns='http://www.w3.org/2000/svg'%3E%3Cfilter id='noiseFilter'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='0.85' numOctaves='4' stitchTiles='stitch'/%3E%3C/filter%3E%3Crect width='100%25' height='100%25' filter='url(%23noiseFilter)'/%3E%3C/svg%3E");
  transition: opacity 0.5s ease;
}

/* 亮色模式下的胶片颗粒 - 呈 multiply 模式，不透明度略降，提供 pure white 磨砂玻璃颗粒触感 */
.noise-overlay.light-mode-noise {
  mix-blend-mode: multiply;
  opacity: 0.038;
}
</style>
