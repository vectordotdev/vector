const goldenAngle = Math.PI * (3 - Math.sqrt(5));
const portraitGap = 3;
const spiralStep = 4;

function packPortraits(list, width) {
  const portraits = Array.from(list.children, (item) => ({
    item,
    radius: (item.getBoundingClientRect().width + portraitGap) / 2
  })).sort((a, b) => b.radius - a.radius);

  if (!portraits.length || width < portraits[0].radius * 4) {
    list.removeAttribute("data-packed");
    return;
  }

  const horizontalStretch = Math.max(1, width / 480);
  const placed = [];
  let previousRadius;
  let candidate = 0;

  for (const { item, radius } of portraits) {
    // Smaller portraits can fit in gaps that the previous size skipped.
    if (radius !== previousRadius) {
      candidate = 0;
      previousRadius = radius;
    }

    let x, y;
    do {
      const angle = candidate * goldenAngle;
      const distance = spiralStep * Math.sqrt(candidate);
      x = width / 2 + distance * horizontalStretch * Math.cos(angle);
      y = distance * Math.sin(angle);
      candidate++;
    } while (
      x < radius ||
      x + radius > width ||
      placed.some((portrait) => (portrait.x - x) ** 2 + (portrait.y - y) ** 2 < (portrait.radius + radius) ** 2)
    );
    placed.push({ item, x, y, radius });
  }

  const top = Math.min(...placed.map(({ y, radius }) => y - radius));
  const bottom = Math.max(...placed.map(({ y, radius }) => y + radius));
  for (const { item, x, y, radius } of placed) {
    item.style.setProperty("--portrait-x", `${x - radius + portraitGap / 2}px`);
    item.style.setProperty("--portrait-y", `${y - radius - top + portraitGap / 2}px`);
  }
  list.style.setProperty("--cloud-height", `${bottom - top}px`);
  list.setAttribute("data-packed", "");
}

for (const list of document.querySelectorAll(".contributor-cloud-avatars ul")) {
  list.addEventListener(
    "error",
    ({ target }) => {
      if (target instanceof HTMLImageElement) {
        target.hidden = true;
      }
    },
    true
  );
  for (const image of list.querySelectorAll("img")) {
    if (image.complete && image.naturalWidth === 0) {
      image.hidden = true;
    }
  }

  let previousWidth;
  new ResizeObserver(
    ([
      {
        contentRect: { width }
      }
    ]) => {
      if (width !== previousWidth) {
        previousWidth = width;
        packPortraits(list, width);
      }
    }
  ).observe(list);
}
