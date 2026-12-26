/** How a message's time reads in the transcript: short today, dated before that. */
export function messageTime(at: number, now: number = Date.now()): string {
  const then = new Date(at);
  const today = new Date(now);
  const time = then.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
  if (then.toDateString() === today.toDateString()) return time;
  const date = then.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    ...(then.getFullYear() !== today.getFullYear() && { year: "numeric" }),
  });
  return `${date}, ${time}`;
}
