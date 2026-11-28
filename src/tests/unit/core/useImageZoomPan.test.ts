import { defineComponent, h, ref } from "vue";
import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";
import { useImageZoomPan } from "@/core/composables/useImageZoomPan";

function mountZoomPan(options: {
  rect: { left: number; top: number; width: number; height: number };
  naturalWidth: number;
  naturalHeight: number;
}) {
  let api!: ReturnType<typeof useImageZoomPan>;
  const Host = defineComponent({
    setup() {
      const containerRef = ref<HTMLElement | null>(null);
      const imageRef = ref<HTMLImageElement | null>(null);
      api = useImageZoomPan(containerRef, imageRef);
      return () =>
        h(
          "div",
          {
            ref: containerRef,
            onTouchstart: api.handleTouchStart,
            onTouchmove: api.handleTouchMove,
            onTouchend: api.handleTouchEnd,
          },
          [h("img", { ref: imageRef })],
        );
    },
  });
  const wrapper = mount(Host);
  const container = wrapper.element as HTMLElement;
  const img = wrapper.get("img").element as HTMLImageElement;
  Object.defineProperty(container, "clientWidth", { value: options.rect.width, configurable: true });
  Object.defineProperty(container, "clientHeight", { value: options.rect.height, configurable: true });
  container.getBoundingClientRect = () => ({
    ...options.rect,
    right: options.rect.left + options.rect.width,
    bottom: options.rect.top + options.rect.height,
    x: options.rect.left,
    y: options.rect.top,
    toJSON: () => ({}),
  });
  Object.defineProperty(img, "naturalWidth", { value: options.naturalWidth, configurable: true });
  Object.defineProperty(img, "naturalHeight", { value: options.naturalHeight, configurable: true });
  return { wrapper, api };
}

function touchEvent(type: string, points: Array<{ x: number; y: number }>) {
  const touches = points.map((p, i) => ({ identifier: i, clientX: p.x, clientY: p.y }));
  const ev = new Event(type, { bubbles: true, cancelable: true }) as unknown as TouchEvent;
  Object.defineProperty(ev, "touches", { value: touches });
  Object.defineProperty(ev, "changedTouches", { value: touches });
  return ev;
}

describe("useImageZoomPan", () => {
  it("aligns pinch pivot to container rect center without vertical drift from top offset", () => {
    const { wrapper, api } = mountZoomPan({
      rect: { left: 0, top: 100, width: 400, height: 600 },
      naturalWidth: 800,
      naturalHeight: 1200,
    });

    // Container center in viewport coordinates is (200, 100 + 300 = 400)
    api.handleTouchStart(touchEvent("touchstart", [{ x: 150, y: 400 }, { x: 250, y: 400 }]));
    api.handleTouchMove(touchEvent("touchmove", [{ x: 100, y: 400 }, { x: 300, y: 400 }]));

    expect(api.zoom.value).toBeGreaterThan(1.5);
    expect(api.panX.value).toBeCloseTo(0, 5);
    expect(api.panY.value).toBeCloseTo(0, 5);
    wrapper.unmount();
  });

  it("locks out single-finger pan when lifting one finger from a pinch until all fingers release", () => {
    const { wrapper, api } = mountZoomPan({
      rect: { left: 0, top: 80, width: 400, height: 600 },
      naturalWidth: 800,
      naturalHeight: 1200,
    });

    api.handleTouchStart(touchEvent("touchstart", [{ x: 150, y: 380 }, { x: 250, y: 380 }]));
    api.handleTouchMove(touchEvent("touchmove", [{ x: 100, y: 380 }, { x: 300, y: 380 }]));
    const zoomAfterPinch = api.zoom.value;
    const panXAfterPinch = api.panX.value;
    const panYAfterPinch = api.panY.value;

    // First finger lifts -> remaining finger moves slightly before lifting
    api.handleTouchEnd(touchEvent("touchend", [{ x: 300, y: 380 }]));
    expect(api.gestureMode.value).toBe("pinch-end");

    api.handleTouchMove(touchEvent("touchmove", [{ x: 345, y: 430 }]));
    expect(api.panX.value).toBe(panXAfterPinch);
    expect(api.panY.value).toBe(panYAfterPinch);
    expect(api.zoom.value).toBe(zoomAfterPinch);

    // Putting second finger back down smoothly resumes pinching
    api.handleTouchStart(touchEvent("touchstart", [{ x: 345, y: 430 }, { x: 145, y: 430 }]));
    expect(api.gestureMode.value).toBe("pinch");

    // Lifting all fingers returns to idle
    api.handleTouchEnd(touchEvent("touchend", []));
    expect(api.gestureMode.value).toBe("none");
    wrapper.unmount();
  });
});
