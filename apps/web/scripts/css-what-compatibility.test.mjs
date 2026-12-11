import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import { pathToFileURL } from "node:url";

const webRequire = createRequire(new URL("../package.json", import.meta.url));
const lockfilePath = new URL("../../../pnpm-lock.yaml", import.meta.url);

function parseSemverTriplet(version) {
  const match = /^(\d+)\.(\d+)\.(\d+)/.exec(version);
  assert.ok(match, `Expected semver version, received: ${version}`);
  return match.slice(1, 4).map(Number);
}

function isAtLeast810(version) {
  const [major, minor] = parseSemverTriplet(version);
  return major > 8 || (major === 8 && minor >= 1);
}

function resolveTransitiveChain() {
  const rainbowkitEntryPath = webRequire.resolve("@rainbow-me/rainbowkit");
  const rainbowkitRequire = createRequire(rainbowkitEntryPath);
  const vanillaExtractPkgPath = rainbowkitRequire.resolve(
    "@vanilla-extract/css/package.json"
  );
  const vanillaExtractRequire = createRequire(vanillaExtractPkgPath);
  const cssWhatPkgPath = vanillaExtractRequire.resolve("css-what/package.json");

  return {
    rainbowkitEntryPath,
    rainbowkitRequire,
    vanillaExtractPkgPath,
    vanillaExtractRequire,
    cssWhatPkgPath,
  };
}

test("pnpm-lock.yaml resolves every css-what entry to >= 8.1.0", () => {
  const lockfile = readFileSync(lockfilePath, "utf8");
  const packagesSectionIndex = lockfile.indexOf("\npackages:\n");
  assert.notEqual(
    packagesSectionIndex,
    -1,
    "Expected packages section in pnpm-lock.yaml"
  );
  const resolvedSections = lockfile.slice(packagesSectionIndex);

  const packageHeaderMatches = [
    ...resolvedSections.matchAll(/^\s{2}'?css-what@([^':(\s]+)'?:/gm),
  ].map((match) => match[1]);
  const dependencyMatches = [
    ...resolvedSections.matchAll(/^\s+css-what:\s+'?(\d+\.\d+\.\d+[^'\s(]*)'?/gm),
  ].map((match) => match[1]);

  assert.ok(
    packageHeaderMatches.length > 0,
    "Expected css-what package entry in pnpm-lock.yaml"
  );
  assert.ok(
    dependencyMatches.length > 0,
    "Expected css-what dependency resolution in pnpm-lock.yaml"
  );

  for (const version of [...packageHeaderMatches, ...dependencyMatches]) {
    assert.equal(
      isAtLeast810(version),
      true,
      `Expected locked css-what >= 8.1.0, found ${version}`
    );
  }
});

test("runtime supports require(esm) and resolves patched css-what >= 8.1.0", () => {
  assert.equal(
    process.features.require_module,
    true,
    "Expected Node.js unflagged require(esm) support (Node >= 20.19.0 / >= 22.12.0)"
  );

  const { vanillaExtractRequire, cssWhatPkgPath } = resolveTransitiveChain();
  const cssWhatPkg = JSON.parse(readFileSync(cssWhatPkgPath, "utf8"));
  assert.equal(isAtLeast810(cssWhatPkg.version), true);
  assert.equal(cssWhatPkg.type, "module");

  const cssWhat = vanillaExtractRequire("css-what");
  assert.equal(typeof cssWhat.parse, "function");
  assert.equal(typeof cssWhat.stringify, "function");

  // GHSA-2xp8-p559-r942 (#451) & GHSA-9j36-46c5-8qff (#450): iterative deep nesting
  const deeplyNested = `${":not(".repeat(8000)}a${")".repeat(8000)}`;
  const ast = cssWhat.parse(deeplyNested);
  assert.equal(cssWhat.stringify(ast), deeplyNested);

  // GHSA-4x64-245j-54h4 (#452): structural delimiters rejected / escaped
  const escapedOutput = cssWhat.stringify(cssWhat.parse(".scope\\{\\} body"));
  assert.equal(escapedOutput.includes("{}"), false);
  assert.throws(() => cssWhat.parse(".scope }body{color:red}x"));
});

test("rainbowkit and vanilla-extract work across CommonJS and ESM with css-what >= 8.1.0", async () => {
  const { rainbowkitRequire, vanillaExtractPkgPath } = resolveTransitiveChain();
  const vanillaExtractPkg = JSON.parse(
    readFileSync(vanillaExtractPkgPath, "utf8")
  );

  // Actual @rainbow-me/rainbowkit runtime subpaths
  const sprinklesUtils = rainbowkitRequire(
    "@vanilla-extract/sprinkles/createUtils"
  );
  const sprinklesRuntime = rainbowkitRequire(
    "@vanilla-extract/sprinkles/createRuntimeSprinkles"
  );
  const dynamic = rainbowkitRequire("@vanilla-extract/dynamic");
  const recipe = rainbowkitRequire("@vanilla-extract/css/recipe");

  assert.equal(typeof sprinklesUtils.createMapValueFn, "function");
  assert.equal(typeof sprinklesUtils.createNormalizeValueFn, "function");
  assert.equal(typeof sprinklesRuntime.createSprinkles, "function");
  assert.equal(typeof dynamic.assignInlineVars, "function");
  assert.equal(typeof recipe.addRecipe, "function");

  // Direct @vanilla-extract/css CommonJS & ESM transformCss selector paths
  const veRootCjs = rainbowkitRequire("@vanilla-extract/css");
  const { transformCss: transformCssCjs } = rainbowkitRequire(
    "@vanilla-extract/css/transformCss"
  );
  const esmRelativePath = vanillaExtractPkg.exports["./transformCss"].module;
  const veTransformEsmUrl = new URL(
    esmRelativePath,
    pathToFileURL(vanillaExtractPkgPath)
  );
  const { transformCss: transformCssEsm } = await import(
    veTransformEsmUrl.href
  );

  assert.equal(typeof veRootCjs.style, "function");

  const validCssInput = {
    localClassNames: ["target", "parent"],
    composedClassLists: [],
    cssObjs: [
      {
        type: "local",
        selector: "target",
        rule: {
          color: "red",
          selectors: {
            "&:hover": { color: "blue" },
            "&:before": { content: '""' },
            "&::after": { content: '""' },
            "&:where(:hover, :focus):not(.disabled)": { opacity: 0.9 },
            ".parent > &": { color: "green" },
            '&[xml\\:lang|="en"]': { fontWeight: 600 },
          },
        },
      },
    ],
  };

  const cjsOutput = transformCssCjs(validCssInput);
  const esmOutput = transformCssEsm(validCssInput);
  assert.deepEqual(cjsOutput, esmOutput);
  assert.equal(cjsOutput.length, 7);

  for (const invalidSelector of [".other", "& .child", "& > .child", "& + .a"]) {
    for (const runTransform of [transformCssCjs, transformCssEsm]) {
      assert.throws(
        () =>
          runTransform({
            localClassNames: ["target"],
            composedClassLists: [],
            cssObjs: [
              {
                type: "local",
                selector: "target",
                rule: {
                  selectors: {
                    [invalidSelector]: { color: "red" },
                  },
                },
              },
            ],
          }),
        /Invalid selector/
      );
    }
  }
});
