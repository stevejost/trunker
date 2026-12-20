// Canvas plumbing: a canvas sized to its box at the device's pixel ratio,
// redrawn in an animation frame when its data, its size or its inputs
// change, never per data point and never through a React render.

import { useEffect, useLayoutEffect, useRef } from "react";
import type { RefObject } from "react";

import type { SignalStore } from "../signal/store.ts";

/** Draws a whole canvas; width and height are in CSS pixels, the context already scaled. */
export type Draw = (context: CanvasRenderingContext2D, width: number, height: number) => void;

/**
 * Keep a canvas drawn by `draw`: on resize, when `inputs` change, and
 * (unless the screen is paused) when the store has new data. At most one
 * draw per animation frame.
 */
export function useCanvas(store: SignalStore, draw: Draw, inputs: readonly unknown[]): RefObject<HTMLCanvasElement | null> {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const drawRef = useRef(draw);
  const frameRef = useRef<number | null>(null);
  const scheduleRef = useRef<() => void>(() => {});

  useLayoutEffect(() => {
    drawRef.current = draw;
  });

  useEffect(() => {
    const canvas = canvasRef.current;
    if (canvas === null) return undefined;
    const paint = () => {
      frameRef.current = null;
      const context = canvas.getContext("2d");
      if (context === null) return;
      const ratio = window.devicePixelRatio || 1;
      const width = canvas.clientWidth;
      const height = canvas.clientHeight;
      if (canvas.width !== Math.round(width * ratio) || canvas.height !== Math.round(height * ratio)) {
        canvas.width = Math.round(width * ratio);
        canvas.height = Math.round(height * ratio);
      }
      context.setTransform(ratio, 0, 0, ratio, 0, 0);
      context.clearRect(0, 0, width, height);
      drawRef.current(context, width, height);
    };
    const schedule = () => {
      if (frameRef.current === null) frameRef.current = requestAnimationFrame(paint);
    };
    scheduleRef.current = schedule;
    const resize = new ResizeObserver(schedule);
    resize.observe(canvas);
    const unsubscribe = store.subscribeData(() => {
      if (!store.getSnapshot().paused) schedule();
    });
    schedule();
    return () => {
      resize.disconnect();
      unsubscribe();
      if (frameRef.current !== null) cancelAnimationFrame(frameRef.current);
      frameRef.current = null;
    };
  }, [store]);

  useEffect(() => {
    // The inputs are the caller's dependency list.
    scheduleRef.current();
  }, inputs);

  return canvasRef;
}
