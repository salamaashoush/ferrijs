// Type declarations for `ferrijs/test`, the test API the ferrijs test
// runner serves (Playwright's, without the browser). At run time the
// module is native to the engine; these declarations are only the
// editor and type-checking surface.

declare module "ferrijs/test" {
  // ── Test runner ──────────────────────────────────────────────────────

  export interface TestDetailsAnnotation {
    type: string;
    description?: string;
  }

  /**
   * A number, or rules by what an attempt failed with: the most generous one that covers
   * an error counts, and one without a `condition` covers all of them. Playwright has only
   * the number.
   */
  export type Retries = number | { count: number; condition?: RegExp }[];

  export interface TestDetails {
    tag?: string | string[];
    annotation?: TestDetailsAnnotation | TestDetailsAnnotation[];
    timeout?: number;
    retries?: Retries;
    /** Named locks: tests sharing one never run at the same time. */
    lock?: string | string[];
  }

  export interface TestProject {
    name: string;
  }

  export interface TestInfoError {
    /** Starts with the class of the error: `Error: no such thing`. */
    message?: string;
    stack?: string;
  }

  export interface TestInfo {
    /** The same on every machine and for every attempt. */
    readonly testId: string;
    readonly title: string;
    readonly titlePath: string[];
    readonly file: string;
    readonly line: number;
    readonly column: number;
    readonly retry: number;
    readonly workerIndex: number;
    readonly parallelIndex: number;
    readonly repeatEachIndex: number;
    readonly timeout: number;
    readonly expectedStatus: 'passed' | 'failed' | 'timedOut' | 'skipped';
    readonly tags: string[];
    /** The locks that the test and its suites declare, whether they are held or not. */
    readonly locks: string[];
    readonly outputDir: string;
    readonly snapshotDir: string;
    readonly snapshotSuffix: string;
    readonly project: TestProject;
    /** The resolved config this run used — Playwright's `FullConfig`. */
    readonly config: Record<string, unknown>;
    /** What the test declared and recorded; pushing onto it records the annotation, as in Playwright. */
    annotations: TestDetailsAnnotation[];
    readonly attachmentCount: number;
    readonly attachments: { name: string; contentType: string; path?: string; body?: Uint8Array }[];
    /** Milliseconds since the attempt began. */
    readonly duration: number;
    /** The first of `errors`. */
    readonly error?: TestInfoError;
    /** What hooks and the body threw and soft assertions found, in the order they came. */
    readonly errors: TestInfoError[];
    /** The body of the test. */
    readonly fn: Function;
    /** How the test stands, once its body has ended. */
    readonly status?: 'passed' | 'failed' | 'timedOut' | 'skipped' | 'interrupted';
    attach(
      name: string,
      contentType: string,
      body: string | Uint8Array | ArrayBuffer,
      options?: undefined
    ): Promise<void>;
    attach(name: string, options: { body?: string | Uint8Array | ArrayBuffer; contentType?: string; path?: string }): Promise<void>;
    annotate(type: string, description?: string): void;
    skip(): void;
    skip(condition: boolean, description?: string): void;
    fixme(): void;
    fixme(condition: boolean, description?: string): void;
    fail(): void;
    fail(condition: boolean, description?: string): void;
    slow(): void;
    slow(condition: boolean, description?: string): void;
    setTimeout(timeout: number): void;
    outputPath(...pathSegments: string[]): string;
    /**
     * Where a snapshot of `kind` lives — the same path the matcher writes,
     * resolved through `snapshotPathTemplate` / the matcher's own
     * `pathTemplate`. Several segments are joined as a path; a trailing
     * `{ kind }` selects the matcher (`'snapshot'` by default).
     */
    snapshotPath(...name: string[]): string;
    snapshotPath(...nameThenOptions: [...name: string[], options: { kind: 'snapshot' | 'screenshot' | 'aria' }]): string;
  }

  /// Playwright's `Location` — a file plus a 1-based position in it.
  export interface Location {
    file: string;
    line: number;
    column: number;
  }

  /// The argument a `test.step` body receives (Playwright's
  /// `TestStepInfo`). `annotations` mirrors upstream's implementation
  /// field: pushing onto it records the annotation on the step.
  export interface TestStepInfo {
    readonly titlePath: string[];
    annotations: TestDetailsAnnotation[];
    attach(
      name: string,
      contentType: string,
      body: string | Uint8Array | ArrayBuffer,
      options?: undefined
    ): Promise<void>;
    attach(name: string, options: { body?: string | Uint8Array | ArrayBuffer; contentType?: string; path?: string }): Promise<void>;
    skip(): void;
    skip(condition: boolean, description?: string): void;
  }

  export interface StepOptions {
    /// Attribute an error raised inside the step to the line that called
    /// it, rather than to the line that raised it.
    box?: boolean;
    /// Where the step happened, when it is not where it was written — the
    /// `.feature` line a BDD step came from, a generated source.
    location?: Location;
    /// Fail the step (not the test) if the body outlives this.
    ///
    /// Unlike Playwright's, this deadline stands still while the run is
    /// parked at `--debug`.
    timeout?: number;
    /// What the step was called with, for reports (`TestStep.params`).
    params?: { [key: string]: any };
    /// Shown beside the title in reports (`TestStep.subtitle`).
    subtitle?: string;
  }

  export interface StepFunction {
    <T>(title: string, body: (step: TestStepInfo) => T | Promise<T>, options?: StepOptions): Promise<T>;
    /// Report the step as skipped without running its body.
    skip(title: string, body: (step: TestStepInfo) => any | Promise<any>, options?: StepOptions): Promise<void>;
  }

  /** The fixtures every test receives; a host's `test.extend` adds its own. */
  export interface TestFixtures {
    testInfo: TestInfo;
  }

  export type TestBody<TFixtures> = (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>;

  export interface DescribeFunction {
    (body: () => void): void;
    (title: string, body: () => void): void;
    (title: string, details: TestDetails, body: () => void): void;
    serial(title: string, body: () => void): void;
    serial(title: string, details: TestDetails, body: () => void): void;
    parallel(title: string, body: () => void): void;
    parallel(title: string, details: TestDetails, body: () => void): void;
    skip(title: string, body: () => void): void;
    skip(title: string, details: TestDetails, body: () => void): void;
    fixme(title: string, body: () => void): void;
    fixme(title: string, details: TestDetails, body: () => void): void;
    only(title: string, body: () => void): void;
    only(title: string, details: TestDetails, body: () => void): void;
    each<Row>(rows: Row[]): (titleTemplate: string, body: (row: Row) => void) => void;
    configure(options: { mode?: 'serial' | 'parallel' | 'default'; retries?: Retries; timeout?: number; lock?: string | string[] }): void;
  }

  export type FixtureScope = 'test' | 'worker';

  /**
   * The option bag of a `test.extend` fixture tuple.
   *
   * `box` is not `test.step`'s: a step's re-attributes an error to the
   * step's call site, while a fixture's decides whether the fixture
   * appears as a step at all (`'self'` opens none) and how it is grouped
   * (`true`). `timeout` and `title` carry across an override; `box`
   * deliberately does not, so an override stays visible.
   */
  export interface FixtureOptions {
    scope?: FixtureScope;
    auto?: boolean;
    option?: boolean;
    timeout?: number;
    title?: string;
    box?: boolean | 'self';
  }

  /// What a worker-scoped fixture is given as its third argument: the part
  /// of `TestInfo` every test in the worker shares.
  export interface WorkerInfo {
    readonly workerIndex: number;
    readonly parallelIndex: number;
    readonly project: TestProject;
  }

  /// A test-scoped fixture's third argument is the running test's
  /// `TestInfo`; a worker-scoped one (`{ scope: 'worker' }`) gets its
  /// `WorkerInfo`.
  export type FixtureValue<T, TFixtures> =
    | ((fixtures: TFixtures, use: (value: T) => Promise<void>, testInfo: TestInfo) => void | Promise<void>)
    | [
        T | ((fixtures: TFixtures, use: (value: T) => Promise<void>, info: WorkerInfo) => void | Promise<void>),
        FixtureOptions,
      ];

  /// The callback form of `test.skip` / `fixme` / `fail` / `slow`, which
  /// only has a meaning at file or describe scope: it is kept and
  /// evaluated per test with THAT test's fixtures, so one call can decide
  /// a whole group.
  ///
  /// Declared returning `boolean` because that is Playwright's own
  /// declaration (`ConditionBody`, `types/test.d.ts:2729`); both runtimes
  /// await the result, so an async callback works and simply is not typed.
  export type ConditionBody<TFixtures> = (fixtures: TFixtures) => boolean;

  export interface TestType<TFixtures = TestFixtures> {
    (title: string, body: TestBody<TFixtures>): void;
    (title: string, details: TestDetails, body: TestBody<TFixtures>): void;

    skip(title: string, body: TestBody<TFixtures>): void;
    skip(title: string, details: TestDetails, body: TestBody<TFixtures>): void;
    skip(): void;
    skip(description: string): void;
    skip(condition: boolean, description?: string): void;
    skip(callback: ConditionBody<TFixtures>, description?: string): void;

    fixme(title: string, body: TestBody<TFixtures>): void;
    fixme(title: string, details: TestDetails, body: TestBody<TFixtures>): void;
    fixme(): void;
    fixme(description: string): void;
    fixme(condition: boolean, description?: string): void;
    fixme(callback: ConditionBody<TFixtures>, description?: string): void;

    fail(title: string, body: TestBody<TFixtures>): void;
    fail(title: string, details: TestDetails, body: TestBody<TFixtures>): void;
    fail(): void;
    fail(description: string): void;
    fail(condition: boolean, description?: string): void;
    fail(callback: ConditionBody<TFixtures>, description?: string): void;

    slow(title: string, body: TestBody<TFixtures>): void;
    slow(title: string, details: TestDetails, body: TestBody<TFixtures>): void;
    slow(): void;
    slow(description: string): void;
    slow(condition: boolean, description?: string): void;
    slow(callback: ConditionBody<TFixtures>, description?: string): void;

    only(title: string, body: TestBody<TFixtures>): void;
    only(title: string, details: TestDetails, body: TestBody<TFixtures>): void;

    each<Row>(rows: Row[]): (titleTemplate: string, body: (fixtures: TFixtures, row: Row) => void | Promise<void>) => void;

    beforeAll(body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    beforeAll(title: string, body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    afterAll(body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    afterAll(title: string, body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    beforeEach(body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    beforeEach(title: string, body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    afterEach(body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;
    afterEach(title: string, body: (fixtures: TFixtures, testInfo: TestInfo) => void | Promise<void>): void;

    use(options: Record<string, unknown>): void;
    setTimeout(timeout: number): void;
    /**
     * End the running test with an error. Called in a listener or a timer, or where
     * something catches it, it ends the test all the same.
     */
    abort(message?: string): never;
    info(): TestInfo;
    step: StepFunction;
    extend<T extends object>(fixtures: {
      [K in keyof T]: FixtureValue<T[K], TFixtures & T>;
    }): TestType<TFixtures & T>;

    describe: DescribeFunction;
  }

  /// Playwright's `selectors`: custom selector engines and the attribute
  /// `getByTestId` reads.

  export const test: TestType;
  export const describe: DescribeFunction;

  /// The unextended root `test`, before any `extend` — Playwright's
  /// `_baseTest`. It is the same object as `test`, exported under the name
  /// a suite that composes fixture chains expects.
  export const _baseTest: TestType;

  /** The fixtures of every `test` in the list, intersected. */
  type MergedFixtures<List> = List extends [TestType<infer T>, ...infer Rest] ? T & MergedFixtures<Rest> : TestFixtures;

  /**
   * Compose independent `test.extend` chains into one `test`. Fixtures the
   * chains share are registered once, so a shared registration never
   * becomes an override of itself.
   */
  export function mergeTests<List extends unknown[]>(...tests: List): TestType<MergedFixtures<List>>;

  // ── Expect ───────────────────────────────────────────────────────────

  export interface GenericMatchers {
    toBe(expected: unknown): void;
    toEqual(expected: unknown): void;
    toStrictEqual(expected: unknown): void;
    toBeNull(): void;
    toBeUndefined(): void;
    toBeDefined(): void;
    toBeTruthy(): void;
    toBeFalsy(): void;
    toBeNaN(): void;
    toBeCloseTo(expected: number, numDigits?: number): void;
    toBeGreaterThan(expected: number): void;
    toBeGreaterThanOrEqual(expected: number): void;
    toBeLessThan(expected: number): void;
    toBeLessThanOrEqual(expected: number): void;
    toContain(expected: unknown): void;
    toContainEqual(expected: unknown): void;
    toHaveLength(length: number): void;
    toHaveProperty(path: string | Array<string | number>, value?: unknown): void;
    toMatch(pattern: string | RegExp): void;
    toMatchObject(subset: object): void;
    toBeInstanceOf(ctor: Function): void;
    toThrow(matcher?: string | RegExp | Function | { message?: string | RegExp; name?: string }): void | Promise<void>;
    /** The same as `toThrow`, under the other name Jest has for it. */
    toThrowError(matcher?: string | RegExp | Function | { message?: string | RegExp; name?: string }): void | Promise<void>;
    /** A string compares line by line with its baseline, bytes exactly. */
    toMatchSnapshot(name?: string | ReadonlyArray<string>): void;
    toMatchSnapshot(options?: { name?: string | ReadonlyArray<string> }): void;
  }

  // `.resolves` / `.rejects` settle the subject first, so every matcher
  // under them returns a Promise and must be awaited.
  export type Promisified<T> = {
    [K in keyof T]: T[K] extends (...args: infer A) => unknown ? (...args: A) => Promise<void> : T[K];
  };

  export type SettledAssertions<T = unknown> = Promisified<GenericMatchers> & {
    not: Promisified<GenericMatchers>;
  };

  export type ValueAssertions<T = unknown> = GenericMatchers & {
    not: GenericMatchers;
    resolves: SettledAssertions<Awaited<T>>;
    rejects: SettledAssertions;
  };

  /// Playwright: `expect(actual, messageOrOptions?: string | { message?: string })`.
  export type ExpectMessage = string | { message?: string };

  export type PollAssertions = Promisified<GenericMatchers> & {
    toSatisfy(predicate: (value: unknown) => boolean): Promise<void>;
    not: PollAssertions;
  };

  /// The `this` a custom matcher body reads.
  export interface MatcherState {
    readonly isNot: boolean;
    readonly isSoft: boolean;
    readonly promise: '' | 'resolves' | 'rejects';
    readonly timeout: number;
    /// What the step of this assertion is called.
    readonly title: string;
    readonly customTesters: unknown[];
    readonly utils: {
      printReceived(value: unknown): string;
      printExpected(value: unknown): string;
      stringify(value: unknown): string;
      printWithType<T>(name: string, value: T, print?: (value: T) => string): string;
      matcherHint(
        name: string,
        received?: string,
        expected?: string,
        options?: { comment?: string; isNot?: boolean; promise?: string; secondArgument?: string },
      ): string;
      matcherErrorMessage(hint: string, generic: string, specific?: string): string;
      /// Line by line, without color, as all of these are.
      diff(expected: unknown, received: unknown): string;
      pluralize(word: string, count: number): string;
      EXPECTED_COLOR(text: string): string;
      RECEIVED_COLOR(text: string): string;
      INVERTED_COLOR(text: string): string;
      DIM_COLOR(text: string): string;
      BOLD_WEIGHT(text: string): string;
    };
    /// As `toEqual` compares, or `toStrictEqual`. Upstream's refuses to run.
    equals(a: unknown, b: unknown, customTesters?: unknown[], strict?: boolean): boolean;
  }

  export interface MatcherReturn {
    pass: boolean;
    message?: string | (() => string);
    expected?: unknown;
    actual?: unknown;
    log?: string[];
  }

  export type MatcherFunction = (
    this: MatcherState,
    received: any,
    ...args: any[]
  ) => MatcherReturn | Promise<MatcherReturn>;

  /// A registered matcher as it is called: the receiver is bound, and an
  /// async body makes the call awaitable.
  export type ToUserMatchers<E> = {
    [K in keyof E]: E[K] extends (this: any, received: any, ...args: infer A) => infer R
      ? (...args: A) => R extends Promise<unknown> ? Promise<void> : void
      : never;
  };

  type MergedMatchers<List> = List extends [ExpectBase<infer E>, ...infer Rest] ? E & MergedMatchers<Rest> : {};

  /// Every registered matcher is published as an asymmetric one too, so it
  /// can stand in for a value inside `toEqual` / `toMatchObject`.
  export type ToUserAsymmetric<E> = {
    [K in keyof E]: E[K] extends (this: any, received: any, ...args: infer A) => unknown ? (...args: A) => unknown : never;
  };

  /// Custom matchers reach `.`, `.not`, `.resolves` and `.rejects`, the
  /// same four places a built-in does.
  type UserChain<E> = ToUserMatchers<E> & { not: ToUserMatchers<E> };
  type SettledUser<E> = Promisified<ToUserMatchers<E>> & { not: Promisified<ToUserMatchers<E>> };

  export interface ExpectBase<E = {}> {
    (fn: () => unknown | Promise<unknown>, messageOrOptions?: ExpectMessage): ValueAssertions &
      ToUserMatchers<E> & {
        toPass(options?: { timeout?: number; intervals?: number[] }): Promise<void>;
        not: GenericMatchers &
          ToUserMatchers<E> & { toPass(options?: { timeout?: number; intervals?: number[] }): Promise<void> };
      };
    <T>(value: T, messageOrOptions?: ExpectMessage): ValueAssertions<T> &
      UserChain<E> & {
        resolves: SettledAssertions<Awaited<T>> & SettledUser<E>;
        rejects: SettledAssertions & SettledUser<E>;
      };

    /// Register custom matchers. The result carries them; a name that is
    /// not a built-in also becomes available on THIS expect, so
    /// `expect.extend({...})` works without capturing the return value.
    extend<M extends Record<string, MatcherFunction>>(matchers: M): Expect<E & M>;
    /// A new expect with these defaults — the receiver is unchanged.
    configure(configuration: { message?: string; timeout?: number; soft?: boolean }): Expect<E>;
    /// Jest compatibility; answers an empty object.
    getState(): Record<string, unknown>;
    /// The soft expect: failures are recorded rather than thrown.
    readonly soft: Expect<E>;
    poll(
      fn: () => unknown | Promise<unknown>,
      messageOrOptions?: string | { message?: string; timeout?: number; intervals?: number[] },
    ): PollAssertions;
    any(ctor: Function): unknown;
    anything(): unknown;
    arrayContaining(items: unknown[]): unknown;
    objectContaining(subset: object): unknown;
    stringContaining(substring: string): unknown;
    stringMatching(pattern: string | RegExp): unknown;
    closeTo(value: number, numDigits?: number): unknown;
    arrayOf(sample: unknown): unknown;
    not: {
      any(ctor: Function): unknown;
      anything(): unknown;
      arrayContaining(items: unknown[]): unknown;
      objectContaining(subset: object): unknown;
      stringContaining(substring: string): unknown;
      stringMatching(pattern: string | RegExp): unknown;
      closeTo(value: number, numDigits?: number): unknown;
      arrayOf(sample: unknown): unknown;
    } & ToUserAsymmetric<E>;
  }

  /// `expect` itself: the assertion factory plus every asymmetric matcher,
  /// including the ones `extend` registered.
  export type Expect<E = {}> = ExpectBase<E> & ToUserAsymmetric<E>;

  export const expect: Expect;

  /// One expect exposing every custom matcher of the expects passed in.
  export function mergeExpects<List extends unknown[]>(...expects: List): Expect<MergedMatchers<List>>;
}

declare module "@playwright/test" {
  export * from "ferrijs/test";
}
