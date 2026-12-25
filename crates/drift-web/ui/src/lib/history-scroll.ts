/**
 * Scrolling back through a transcript that grows at the top.
 *
 * Two decisions, kept apart from the component so they can be tested without a
 * browser: when the reader is close enough to the top that the page before
 * should be fetched, and where to put the scroll position once it has been put
 * in front, so that what they were reading does not move.
 */

/** How close to the top of the transcript, in pixels, counts as "about to run out". */
export const NEAR_TOP_PX = 200;

/** What a scrolling element reports about itself. */
export interface ScrollMetrics {
  readonly scrollTop: number;
  readonly scrollHeight: number;
  readonly clientHeight: number;
}

/**
 * Whether the transcript is on screen but too short to scroll. A reader of one
 * could never reach the top to ask for more, so more is fetched for them.
 *
 * A pane that is not displayed measures zero in every direction. That is not
 * "too short": fetching for it would quietly pull in the whole history of every
 * session the reader is not even looking at.
 */
export function cannotScroll(metrics: ScrollMetrics): boolean {
  return metrics.clientHeight > 0 && metrics.scrollHeight <= metrics.clientHeight;
}

/** Whether to fetch the page before what is showing. Never for a pane that is not displayed. */
export function shouldLoadOlder(metrics: ScrollMetrics, threshold = NEAR_TOP_PX): boolean {
  return metrics.clientHeight > 0 && (metrics.scrollTop <= threshold || cannotScroll(metrics));
}

/**
 * The scroll position that keeps the same content in view after content was
 * added above it. `before` and `after` are one measure taken either side of the
 * change that moves by exactly what was added: the bottom edge of the message
 * that used to be first, or failing that the height of the whole transcript.
 */
export function anchoredScrollTop(scrollTop: number, before: number, after: number): number {
  return scrollTop + Math.max(0, after - before);
}
