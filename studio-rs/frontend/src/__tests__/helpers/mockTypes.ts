/**
 * Test-only escape hatch for hand-rolled mock objects (fake WebSocket, fake
 * xterm Terminal, fake audio processor) whose shape is open-ended and mutated
 * by the code under test. It is a dynamic boundary, not a real domain type.
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export type MockBag = Record<string, any>;

/** A promise resolver captured out of a `new Promise((resolve) => ...)`. */
export type Resolver<T = unknown> = (value: T) => void;
