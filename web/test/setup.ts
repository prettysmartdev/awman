import { afterEach } from 'vitest';

// Node-only protocol tests need a page hostname before their modules import.
// jsdom component tests supply their own location.
if (typeof globalThis.location === 'undefined') {
  Object.defineProperty(globalThis, 'location', {
    value: { hostname: '127.0.0.1', protocol: 'http:' },
    configurable: true,
  });
}

// Testing Library only registers its automatic cleanup when vitest globals
// are enabled, which this suite does not do. Unmount rendered trees after
// every jsdom test so one test's dialogs never leak into the next.
afterEach(async () => {
  if (typeof document === 'undefined') return;
  const { cleanup } = await import('@testing-library/react');
  cleanup();
});
