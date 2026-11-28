import { computed, onUnmounted, ref, type Ref } from "vue";

export type ImageGestureMode = "none" | "pan" | "pinch";

export function useImageZoomPan(
  containerRef: Ref<HTMLElement | null>,
  imageRef: Ref<HTMLImageElement | null>,
) {
  const zoom = ref(1);
  const panX = ref(0);
  const panY = ref(0);
  const isAnimating = ref(false);
  const gestureMode = ref<ImageGestureMode>("none");

  let touchStartDist = 0;
  let touchStartZoom = 1;
  let touchStartPanX = 0;
  let touchStartPanY = 0;
  let touchStartMidX = 0;
  let touchStartMidY = 0;

  let singleTouchStartX = 0;
  let singleTouchStartY = 0;
  let lastTapTime = 0;
  let animationTimer: ReturnType<typeof setTimeout> | null = null;

  function clearAnimationTimer(): void {
    if (animationTimer !== null) {
      clearTimeout(animationTimer);
      animationTimer = null;
    }
  }

  function scheduleAnimationEnd(): void {
    clearAnimationTimer();
    isAnimating.value = true;
    animationTimer = setTimeout(() => {
      animationTimer = null;
      isAnimating.value = false;
    }, 250);
  }

  const imageStyle = computed(() => ({
    transform: `translate3d(${panX.value}px, ${panY.value}px, 0) scale(${zoom.value})`,
    transition: isAnimating.value
      ? "transform 0.25s cubic-bezier(0.16, 1, 0.3, 1)"
      : "none",
  }));

  function getNaturalImageRenderSize() {
    if (!imageRef.value || !containerRef.value) return { width: 0, height: 0 };
    const img = imageRef.value;
    const container = containerRef.value;

    const cw = container.clientWidth;
    const ch = container.clientHeight;
    const iw = img.naturalWidth;
    const ih = img.naturalHeight;

    if (!iw || !ih) return { width: cw, height: ch };

    const containerRatio = cw / ch;
    const imageRatio = iw / ih;

    let renderWidth = cw;
    let renderHeight = ch;

    if (imageRatio > containerRatio) {
      renderHeight = cw / imageRatio;
    } else {
      renderWidth = ch * imageRatio;
    }

    return { width: renderWidth, height: renderHeight };
  }

  function clampPan(animate = true): void {
    if (!containerRef.value || !imageRef.value) return;

    const { width: iw, height: ih } = getNaturalImageRenderSize();
    const cw = containerRef.value.clientWidth;
    const ch = containerRef.value.clientHeight;

    const scaledW = iw * zoom.value;
    const scaledH = ih * zoom.value;

    let minPanX = 0;
    let maxPanX = 0;
    let minPanY = 0;
    let maxPanY = 0;

    if (scaledW > cw) {
      maxPanX = (scaledW - cw) / 2;
      minPanX = -maxPanX;
    }
    if (scaledH > ch) {
      maxPanY = (scaledH - ch) / 2;
      minPanY = -maxPanY;
    }

    const targetPanX = Math.min(maxPanX, Math.max(minPanX, panX.value));
    const targetPanY = Math.min(maxPanY, Math.max(minPanY, panY.value));

    if (targetPanX !== panX.value || targetPanY !== panY.value) {
      if (animate) {
        scheduleAnimationEnd();
      }
      panX.value = targetPanX;
      panY.value = targetPanY;
    }
  }

  function limitPanDuringMove(px: number, py: number, currentZoom: number) {
    if (!containerRef.value || !imageRef.value) return { x: px, y: py };

    const { width: iw, height: ih } = getNaturalImageRenderSize();
    const cw = containerRef.value.clientWidth;
    const ch = containerRef.value.clientHeight;

    const scaledW = iw * currentZoom;
    const scaledH = ih * currentZoom;

    const maxX = scaledW > cw ? (scaledW - cw) / 2 : 0;
    const maxY = scaledH > ch ? (scaledH - ch) / 2 : 0;

    const extraX = cw * 0.3;
    const extraY = ch * 0.3;

    const limitX = maxX + extraX;
    const limitY = maxY + extraY;

    return {
      x: Math.min(limitX, Math.max(-limitX, px)),
      y: Math.min(limitY, Math.max(-limitY, py)),
    };
  }

  function resetGestureState(): void {
    clearAnimationTimer();
    isAnimating.value = false;
    gestureMode.value = "none";
    zoom.value = 1;
    panX.value = 0;
    panY.value = 0;
    touchStartDist = 0;
    lastTapTime = 0;
  }

  function resetView(): void {
    scheduleAnimationEnd();
    gestureMode.value = "none";
    zoom.value = 1;
    panX.value = 0;
    panY.value = 0;
  }

  function zoomIn(): void {
    scheduleAnimationEnd();
    zoom.value = Math.min(5, Number((zoom.value + 0.5).toFixed(1)));
    clampPan(false);
  }

  function zoomOut(): void {
    scheduleAnimationEnd();
    zoom.value = Math.max(1, Number((zoom.value - 0.5).toFixed(1)));
    if (zoom.value === 1) {
      panX.value = 0;
      panY.value = 0;
    } else {
      clampPan(false);
    }
  }

  function handleDoubleClick(event: MouseEvent | TouchEvent): void {
    scheduleAnimationEnd();
    if (zoom.value > 1) {
      resetView();
    } else {
      const targetZoom = 2.5;
      let clickX = 0;
      let clickY = 0;

      if (window.TouchEvent && event instanceof TouchEvent) {
        if (event.touches.length > 0) {
          clickX = event.touches[0].clientX;
          clickY = event.touches[0].clientY;
        } else if (event.changedTouches.length > 0) {
          clickX = event.changedTouches[0].clientX;
          clickY = event.changedTouches[0].clientY;
        }
      } else if (event instanceof MouseEvent) {
        clickX = event.clientX;
        clickY = event.clientY;
      }

      if (clickX && clickY && containerRef.value) {
        const rect = containerRef.value.getBoundingClientRect();
        const centerX = rect.left + rect.width / 2;
        const centerY = rect.top + rect.height / 2;

        const offsetX = clickX - centerX;
        const offsetY = clickY - centerY;

        zoom.value = targetZoom;
        panX.value = -offsetX * (targetZoom - 1);
        panY.value = -offsetY * (targetZoom - 1);

        clampPan(false);
      } else {
        zoom.value = targetZoom;
      }
    }
  }

  function handleTouchStart(event: TouchEvent): void {
    clearAnimationTimer();
    isAnimating.value = false;

    const now = Date.now();
    if (event.touches.length === 1 && gestureMode.value === "none") {
      if (now - lastTapTime < 300) {
        if (event.cancelable) event.preventDefault();
        handleDoubleClick(event);
        lastTapTime = 0;
        return;
      }
      lastTapTime = now;
    }

    if (event.touches.length === 1) {
      if (gestureMode.value === "none") {
        gestureMode.value = "pan";
        const t = event.touches[0];
        singleTouchStartX = t.clientX;
        singleTouchStartY = t.clientY;
        touchStartPanX = panX.value;
        touchStartPanY = panY.value;
      }
    } else if (event.touches.length >= 2) {
      gestureMode.value = "pinch";
      const t1 = event.touches[0];
      const t2 = event.touches[1];
      const d = Math.hypot(t2.clientX - t1.clientX, t2.clientY - t1.clientY);
      touchStartDist = d > 20 ? d : 20;
      touchStartZoom = zoom.value;
      touchStartMidX = (t1.clientX + t2.clientX) / 2;
      touchStartMidY = (t1.clientY + t2.clientY) / 2;
      touchStartPanX = panX.value;
      touchStartPanY = panY.value;
    }
  }

  function handleTouchMove(event: TouchEvent): void {
    if (
      zoom.value > 1 ||
      event.touches.length >= 2 ||
      gestureMode.value !== "none"
    ) {
      if (event.cancelable) event.preventDefault();
    }

    if (gestureMode.value === "pan") {
      if (event.touches.length === 1 && zoom.value > 1) {
        const t = event.touches[0];
        const deltaX = t.clientX - singleTouchStartX;
        const deltaY = t.clientY - singleTouchStartY;
        const targetX = touchStartPanX + deltaX;
        const targetY = touchStartPanY + deltaY;

        const limited = limitPanDuringMove(targetX, targetY, zoom.value);
        panX.value = limited.x;
        panY.value = limited.y;
      }
    } else if (gestureMode.value === "pinch") {
      if (event.touches.length >= 2) {
        const t1 = event.touches[0];
        const t2 = event.touches[1];
        const dist = Math.hypot(t2.clientX - t1.clientX, t2.clientY - t1.clientY);

        if (touchStartDist > 20 && containerRef.value) {
          const sensitivity = 0.6;
          const rawFactor = dist / touchStartDist;
          const factor = 1 + (rawFactor - 1) * sensitivity;

          let newZoom = touchStartZoom * factor;
          newZoom = Math.min(6, Math.max(0.8, newZoom));

          const midX = (t1.clientX + t2.clientX) / 2;
          const midY = (t1.clientY + t2.clientY) / 2;

          zoom.value = newZoom;

          const cw = containerRef.value.clientWidth;
          const ch = containerRef.value.clientHeight;
          const vcx = cw / 2;
          const vcy = ch / 2;

          const targetX =
            midX - vcx - factor * (touchStartMidX - vcx - touchStartPanX);
          const targetY =
            midY - vcy - factor * (touchStartMidY - vcy - touchStartPanY);

          const limited = limitPanDuringMove(targetX, targetY, newZoom);
          panX.value = limited.x;
          panY.value = limited.y;
        }
      }
    }
  }

  function handleTouchEnd(event: TouchEvent): void {
    if (event.touches.length === 0) {
      gestureMode.value = "none";
      if (zoom.value < 1.0) {
        resetView();
      } else if (zoom.value > 5.0) {
        scheduleAnimationEnd();
        zoom.value = 5.0;
        clampPan(false);
      } else {
        clampPan(true);
      }
    } else if (event.touches.length === 1) {
      gestureMode.value = "pan";
      const t = event.touches[0];
      singleTouchStartX = t.clientX;
      singleTouchStartY = t.clientY;
      touchStartPanX = panX.value;
      touchStartPanY = panY.value;
    }
  }

  onUnmounted(() => {
    clearAnimationTimer();
  });

  return {
    zoom,
    panX,
    panY,
    isAnimating,
    gestureMode,
    imageStyle,
    resetView,
    resetGestureState,
    zoomIn,
    zoomOut,
    handleDoubleClick,
    handleTouchStart,
    handleTouchMove,
    handleTouchEnd,
  };
}
