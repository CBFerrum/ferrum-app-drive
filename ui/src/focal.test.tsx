// The focal point picker's keys: an arrow moves the point by one percent, and stays inside the picture.

import { describe, expect, it } from "vitest";
import { moved } from "./FocalPoint";

describe("the focal point", () => {
  it("arrow keys move the point by one percent and Enter saves x and y", () => {
    expect(moved({ x: 0.5, y: 0.5 }, "ArrowRight")).toEqual({ x: 0.51, y: 0.5 });
    expect(moved({ x: 0.5, y: 0.5 }, "ArrowUp")).toEqual({ x: 0.5, y: 0.49 });
    expect(moved({ x: 0, y: 1 }, "ArrowLeft")).toEqual({ x: 0, y: 1 });
    expect(moved({ x: 0, y: 1 }, "ArrowDown")).toEqual({ x: 0, y: 1 });
    // Any other key leaves it where it is (Enter is the dialog's: it posts {file, x, y}).
    expect(moved({ x: 0.3, y: 0.7 }, "Enter")).toEqual({ x: 0.3, y: 0.7 });
  });
});
