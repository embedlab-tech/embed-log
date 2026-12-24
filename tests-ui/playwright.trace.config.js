import { defineConfig, devices } from '@playwright/test';

// The trace viewer's locked tests: `npm run test:trace -- dock` runs one file. Every test makes its own report or server.
export default defineConfig({
  testDir: './trace-acceptance',
  timeout: 40_000,
  expect: { timeout: 5_000 },
  workers: 3,
  fullyParallel: true,
  reporter: [['list']],
  outputDir: './test-results/trace',
  use: { headless: true, screenshot: 'only-on-failure', viewport: { width: 1280, height: 900 } },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'], viewport: { width: 1280, height: 900 } } }],
});
