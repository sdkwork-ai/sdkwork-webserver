#!/usr/bin/env node
/**
 * Classify / draft / emit TOML from an nginx.conf for SDKWork http-core-v1.
 *
 * Usage:
 *   node tools/import-nginx-conf.mjs --conf <nginx.conf> [--module-root <path>]
 *   node tools/import-nginx-conf.mjs --conf <nginx.conf> --write-draft <out.json>
 *   node tools/import-nginx-conf.mjs --conf <nginx.conf> --write-toml <out.toml> [--validate]
 *
 * Activation still requires [nginx].enabled = true and zero
 * unsupported/blocked directives. Emitted TOML is a review draft -- it does
 * not overwrite deployments/webserver/server.*.toml by default.
 *
 * Classification is not maintained here: every directive name is looked up in
 * the committed directive support catalog
 * (`specs/nginx-directive-support.catalog.json`), which the
 * `check-nginx-directive-matrix` gate reconciles against the Rust
 * implementation. Accepted-but-unenforced directives are reported as
 * `accepted` (loadable, not rendered) instead of `unsupported`.
 */
import fs from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';

import { parseTomlSubset } from '../../sdkwork-specs/tools/webserver/toml.mjs';
import { validateWebserverToml } from '../../sdkwork-specs/tools/webserver/validate.mjs';
import { retiredNginxActivationBlock } from '../../sdkwork-specs/tools/webserver/retired-nginx.mjs';
import {
  SDKWORK_CERT_ROOT,
  isCanonicalCertPath,
  isCoverageKey,
} from '../../sdkwork-specs/tools/webserver/cert-paths.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, '..');

const CATALOG_PATH = path.join(REPO_ROOT, 'specs', 'nginx-directive-support.catalog.json');

/**
 * The committed directive support catalog is the single source of truth for
 * how an nginx directive is classified (`executable`, `accepted-unenforced`,
 * `unsupported-fail-closed`, `excluded`) and whether the importer can render
 * it into typed TOML (`importer.mapped`). This module never keeps a private
 * directive list; the matrix gate fails if this file stops consuming it.
 */
let cachedCatalog = null;

export function loadDirectiveCatalog() {
  if (cachedCatalog) return cachedCatalog;
  const catalog = JSON.parse(fs.readFileSync(CATALOG_PATH, 'utf8'));
  const byName = new Map();
  for (const entry of catalog.directives) {
    const list = byName.get(entry.name) ?? [];
    list.push(entry);
    byName.set(entry.name, list);
  }
  for (const extension of catalog.extensions ?? []) {
    const list = byName.get(extension.name) ?? [];
    list.push({ ...extension, extension: true });
    byName.set(extension.name, list);
  }
  cachedCatalog = { catalog, byName };
  return cachedCatalog;
}

/** Map an importer block stack to the catalog's nginx context label. */
export function catalogContextOf(item) {
  const stack = item.context ?? [];
  if (stack.length === 0) return 'main';
  const first = stack[0];
  const has = (kind) => stack.includes(kind);
  if (first === 'http') {
    if (has('upstream')) return 'http-upstream';
    if (has('location')) return 'http-location';
    if (has('server')) return 'http-server';
    return 'http';
  }
  if (first === 'stream') {
    if (has('upstream')) return 'stream-upstream';
    if (has('server')) return 'stream-server';
    return 'stream';
  }
  if (first === 'mail') return has('server') ? 'mail-server' : 'mail';
  if (first === 'events') return 'events';
  return 'main';
}

/** Look up the catalog entry that governs this directive in this context. */
export function catalogEntryFor(item) {
  const { byName } = loadDirectiveCatalog();
  const entries = byName.get(item.name);
  if (!entries || entries.length === 0) return { entry: null, context: catalogContextOf(item) };
  const context = catalogContextOf(item);
  const inContext = entries.find((entry) => (entry.contexts ?? []).includes(context)
    || (entry.contexts ?? []).includes('any')
    || entry.extension === true);
  return { entry: inContext ?? entries[0], context, inContext: Boolean(inContext) };
}

const BLOCK_OPENERS = new Set([
  'http', 'server', 'location', 'upstream', 'stream', 'events', 'mail', 'map',
]);

/**
 * Block bodies that are data, not directives. `mapping.rs` treats these blocks
 * as data as well (`every_accepted_ignored_directive_materializes`); flattening
 * `types { text/html html; }` or a `map` body into "directives" was a real
 * classification bug. A `map` block is still recorded as one declaration so it
 * can be carried into the draft; its body lines are attached as opaque data.
 */
const DATA_BLOCKS = new Set(['types', 'charset_map', 'map']);

function parseArgs(argv) {
  const out = {
    conf: null,
    moduleRoot: REPO_ROOT,
    writeDraft: null,
    writeToml: null,
    validate: false,
  };
  for (let i = 2; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--conf') out.conf = argv[++i];
    else if (arg === '--module-root') out.moduleRoot = path.resolve(argv[++i]);
    else if (arg === '--write-draft') out.writeDraft = path.resolve(argv[++i]);
    else if (arg === '--write-toml') out.writeToml = path.resolve(argv[++i]);
    else if (arg === '--validate') out.validate = true;
    else if (arg === '--help' || arg === '-h') out.help = true;
    else throw new Error(`unknown argument: ${arg}`);
  }
  return out;
}

/**
 * nginx configuration tokenizer mirroring `ngx_conf_read_token()`
 * (nginx 1.26.2): `#` comments only at token boundaries, single- and
 * double-quoted strings (each quote type closes only itself), backslash
 * escapes (`\"` `\'` `\\` collapse, `\t` `\r` `\n` become control
 * characters, other `\c` is preserved), `${name}` stays inside one token,
 * and a closing quote requires a following terminator (nginx `need_space`).
 */
class NginxLexer {
  constructor(text, source) {
    this.text = text;
    this.source = source;
    this.pos = 0;
    this.line = 1;
  }

  peek() {
    return this.pos < this.text.length ? this.text[this.pos] : null;
  }

  skipWhitespaceAndComments() {
    for (;;) {
      while (this.peek() !== null && /\s/u.test(this.peek())) {
        if (this.peek() === '\n') this.line += 1;
        this.pos += 1;
      }
      if (this.peek() !== '#') return;
      while (this.peek() !== null && this.peek() !== '\n') this.pos += 1;
    }
  }

  parseDirectives(closing, allowEmptyName = false) {
    const directives = [];
    for (;;) {
      this.skipWhitespaceAndComments();
      const next = this.peek();
      if (next === null) {
        if (closing) throw new Error(`${this.source}:${this.line}: unexpected end of file inside a block`);
        return directives;
      }
      if (next === '}') {
        if (closing !== '}') throw new Error(`${this.source}:${this.line}: unexpected '}'`);
        this.pos += 1;
        return directives;
      }
      directives.push(this.parseDirective(allowEmptyName));
    }
  }

  parseDirective(allowEmptyName = false) {
    const name = this.parseToken();
    // `map` bodies may use the empty quoted string as a key (`'' default;`).
    // nginx only accepts that inside a data block, so the caller opts in.
    if (name === '' && !allowEmptyName) {
      throw new Error(`${this.source}:${this.line}: expected a directive name`);
    }
    const line = this.line;
    const args = [];
    let children = [];
    for (;;) {
      this.skipWhitespaceAndComments();
      const next = this.peek();
      if (next === null) {
        throw new Error(`${this.source}:${line}: directive \`${name}\` is not terminated`);
      }
      if (next === ';') {
        this.pos += 1;
        break;
      }
      if (next === '{') {
        this.pos += 1;
        children = this.parseDirectives('}', DATA_BLOCKS.has(name));
        break;
      }
      if (next === '}') {
        throw new Error(`${this.source}:${line}: directive \`${name}\` is missing ';' or '{'`);
      }
      args.push(this.parseToken());
    }
    return { name, args, children, line, source: this.source };
  }

  parseToken() {
    this.skipWhitespaceAndComments();
    if (this.peek() === null) return '';
    let raw = '';
    let doubleQuoted = false;
    let singleQuoted = false;
    let escaped = false;
    let variable = false;
    let atWordStart = true;
    let wordComplete = false;
    for (;;) {
      const ch = this.peek();
      if (ch === null) {
        if (doubleQuoted || singleQuoted) {
          throw new Error(`${this.source}:${this.line}: unterminated quoted string`);
        }
        break;
      }
      if (escaped) {
        escaped = false;
        this.pos += 1;
        if (ch === '\n') this.line += 1;
        raw += ch;
        atWordStart = false;
        continue;
      }
      if (doubleQuoted || singleQuoted) {
        this.pos += 1;
        if (ch === '\n') this.line += 1;
        if (ch === '\\') {
          raw += '\\';
          escaped = true;
        } else if ((doubleQuoted && ch === '"') || (singleQuoted && ch === "'")) {
          doubleQuoted = false;
          singleQuoted = false;
          wordComplete = true;
        } else {
          raw += ch;
        }
        continue;
      }
      if (wordComplete) {
        if (/[ \t\r\n]/u.test(ch)) {
          this.pos += 1;
          if (ch === '\n') this.line += 1;
        } else if (ch === ')') {
          this.pos += 1;
        } else if (ch === ';' || ch === '{' || ch === '}') {
          break;
        } else {
          throw new Error(`${this.source}:${this.line}: unexpected character ${JSON.stringify(ch)} after a quoted string`);
        }
        return this.unescapeWord(raw);
      }
      if (atWordStart) {
        if (/[ \t\r\n]/u.test(ch)) {
          this.pos += 1;
          if (ch === '\n') this.line += 1;
        } else if (ch === '#' || ch === ';' || ch === '{') {
          break;
        } else if (ch === '\\') {
          this.pos += 1;
          raw += '\\';
          escaped = true;
          atWordStart = false;
        } else if (ch === '"' || ch === "'") {
          this.pos += 1;
          doubleQuoted = ch === '"';
          singleQuoted = ch === "'";
          atWordStart = false;
        } else if (ch === '$') {
          this.pos += 1;
          raw += '$';
          variable = true;
          atWordStart = false;
        } else {
          this.pos += 1;
          raw += ch;
          atWordStart = false;
        }
        continue;
      }
      if (ch === '{' && variable) {
        this.pos += 1;
        raw += '{';
        variable = false;
        continue;
      }
      variable = false;
      if (ch === '\\') {
        this.pos += 1;
        raw += '\\';
        escaped = true;
        continue;
      }
      if (ch === '$') {
        this.pos += 1;
        raw += '$';
        variable = true;
        continue;
      }
      if (/[ \t\r\n;{]/u.test(ch)) {
        break;
      }
      this.pos += 1;
      if (ch === '\n') this.line += 1;
      raw += ch;
    }
    return this.unescapeWord(raw);
  }

  unescapeWord(raw) {
    let out = '';
    for (let i = 0; i < raw.length; i += 1) {
      const ch = raw[i];
      if (ch !== '\\') {
        out += ch;
        continue;
      }
      const next = raw[i + 1];
      if (next === '"' || next === "'" || next === '\\') {
        out += next;
        i += 1;
      } else if (next === 't') {
        out += '\t';
        i += 1;
      } else if (next === 'r') {
        out += '\r';
        i += 1;
      } else if (next === 'n') {
        out += '\n';
        i += 1;
      } else if (next !== undefined) {
        out += '\\' + next;
        i += 1;
      } else {
        out += '\\';
      }
    }
    return out;
  }
}

/** libc-glob-style match used by nginx `include`: `*`, `?`, `[a-z]`/`[!a-z]`. */
function globMatch(pattern, name) {
  if (pattern === '*') return true;
  const memo = new Map();
  const match = (p, n) => {
    const key = `${p}:${n}`;
    if (memo.has(key)) return memo.get(key);
    let result = false;
    if (p === '') {
      result = n === '';
    } else if (p[0] === '*') {
      for (let split = 0; split <= n.length && !result; split += 1) {
        result = match(p.slice(1), n.slice(split));
      }
    } else if (n === '') {
      result = false;
    } else if (p[0] === '?') {
      result = match(p.slice(1), n.slice(1));
    } else if (p[0] === '[') {
      const end = p.indexOf(']');
      if (end === -1) {
        result = p[0] === n[0] && match(p.slice(1), n.slice(1));
      } else {
        let klass = p.slice(1, end);
        let negated = false;
        if (klass[0] === '!' || klass[0] === '^') {
          negated = true;
          klass = klass.slice(1);
        }
        const matched = classMatch(klass, n[0]);
        result = (matched !== negated) && match(p.slice(end + 1), n.slice(1));
      }
    } else {
      result = p[0] === n[0] && match(p.slice(1), n.slice(1));
    }
    memo.set(key, result);
    return result;
  };
  return match(pattern, name);
}

function classMatch(klass, ch) {
  for (let i = 0; i < klass.length; i += 1) {
    if (i + 2 < klass.length && klass[i + 1] === '-') {
      if (klass[i] <= ch && ch <= klass[i + 2]) return true;
      i += 2;
    } else if (klass[i] === ch) {
      return true;
    }
  }
  return false;
}

/** Expand glob `include` patterns across the whole path (libc glob). */
function expandGlobPattern(patternPath) {
  const text = patternPath.split(path.sep).join('/');
  const absolute = text.startsWith('/');
  let current = absolute ? ['/'] : [''];
  const segments = text.split('/').filter((segment) => segment !== '');
  segments.forEach((segment, index) => {
    const isLast = index + 1 === segments.length;
    const next = [];
    if (/[*?[]/u.test(segment)) {
      for (const base of current) {
        const dirPath = base === '/' ? '/' : base;
        let entries = [];
        try {
          entries = fs.readdirSync(dirPath, { withFileTypes: true });
        } catch {
          continue;
        }
        for (const entry of entries) {
          if (!globMatch(segment, entry.name)) continue;
          const candidate = path.join(dirPath, entry.name);
          if (isLast ? entry.isFile() : entry.isDirectory()) next.push(candidate);
        }
      }
    } else {
      for (const base of current) {
        const dirPath = base === '/' ? '/' : base;
        const candidate = path.join(dirPath, segment);
        const exists = fs.existsSync(candidate) && fs.statSync(candidate);
        if (isLast ? exists && exists.isFile() : exists && exists.isDirectory()) {
          next.push(candidate);
        }
      }
    }
    current = next;
  });
  return current.sort();
}

/**
 * Expand `include` directives in a parsed tree. Relative paths resolve
 * against the top-level configuration directory (nginx `conf_prefix`
 * semantics); a glob matching nothing is a no-op, a missing literal path is
 * an error, and a depth budget bounds the expansion like the Rust loader.
 */
function expandIncludes(nodes, baseDir, depth = 0) {
  if (depth > 64) throw new Error(`include expansion exceeds the depth budget at ${baseDir}`);
  const expanded = [];
  for (const node of nodes) {
    if (node.name === 'include') {
      const pattern = node.args[0];
      if (!pattern) throw new Error(`${node.source}:${node.line}: include requires a path pattern`);
      const patternPath = path.isAbsolute(pattern) ? pattern : path.resolve(baseDir, pattern);
      const matches = /[*?[]/u.test(pattern)
        ? expandGlobPattern(patternPath)
        : fs.existsSync(patternPath) && fs.statSync(patternPath).isFile()
          ? [patternPath]
          : null;
      if (matches === null) {
        throw new Error(`${node.source}:${node.line}: include path ${pattern} matches no files`);
      }
      for (const includePath of matches) {
        const includeText = fs.readFileSync(includePath, 'utf8');
        const includeTree = new NginxLexer(includeText, includePath).parseDirectives(null);
        expanded.push(...expandIncludes(includeTree, baseDir, depth + 1));
      }
    } else {
      expanded.push({
        ...node,
        children: expandIncludes(node.children, baseDir, depth + 1),
      });
    }
  }
  return expanded;
}

/**
 * Render a directive node as an nginx statement (used for data-block bodies
 * that are preserved verbatim in the review draft).
 */
function statementOf(node) {
  return `${[node.name, ...node.args].join(' ')};`;
}

/**
 * Flatten a parsed tree into the importer's directive list with contexts.
 *
 * Block bodies that are data (`types`, `charset_map`, `map`) are not
 * directives and are never emitted as such. `map` is emitted once as a block
 * declaration whose body is carried as opaque data; `types`/`charset_map` are
 * emitted as data-block declarations so the report can classify them without
 * inventing child directives.
 */
function flattenDirectives(nodes) {
  const directives = [];
  const stack = [];
  let blockSeq = 0;
  const visit = (node) => {
    const hasBlock = node.children.length > 0;
    const name = node.name;
    if (hasBlock) {
      blockSeq += 1;
      const frame = {
        kind: BLOCK_OPENERS.has(name) ? name : 'anonymous',
        header: [name, ...node.args].join(' '),
        id: blockSeq,
      };
      if (DATA_BLOCKS.has(name)) {
        directives.push({
          name,
          statement: [name, ...node.args].join(' '),
          dataBlock: true,
          blockData: node.children.map(statementOf),
          context: stack.map((item) => item.kind),
          contextHeader: stack.map((item) => item.header || item.kind),
          contextIds: stack.map((item) => item.id),
          serverBlockId: [...stack].reverse().find((item) => item.kind === 'server')?.id ?? null,
          upstreamBlockId: [...stack].reverse().find((item) => item.kind === 'upstream')?.id ?? null,
          locationHeader: [...stack].reverse().find((item) => item.kind === 'location')?.header ?? null,
          upstreamHeader: [...stack].reverse().find((item) => item.kind === 'upstream')?.header ?? null,
          mapHeader: stack.some((item) => item.kind === 'map') ? frame.header : null,
          blockHeader: frame.header,
        });
        return;
      }
      stack.push(frame);
      for (const child of node.children) visit(child);
      stack.pop();
      return;
    }
    directives.push({
      name,
      statement: [name, ...node.args].join(' ') + ';',
      context: stack.map((frame) => frame.kind),
      contextHeader: stack.map((frame) => frame.header || frame.kind),
      contextIds: stack.map((frame) => frame.id),
      serverBlockId: [...stack].reverse().find((frame) => frame.kind === 'server')?.id ?? null,
      upstreamBlockId: [...stack].reverse().find((frame) => frame.kind === 'upstream')?.id ?? null,
      locationHeader: [...stack].reverse().find((frame) => frame.kind === 'location')?.header ?? null,
      upstreamHeader: [...stack].reverse().find((frame) => frame.kind === 'upstream')?.header ?? null,
      mapHeader: stack.some((frame) => frame.kind === 'map')
        ? [...stack].reverse().find((frame) => frame.kind === 'map')?.header ?? null
        : null,
    });
  };
  for (const node of nodes) visit(node);
  return directives;
}

/** Parse (and include-expand) an nginx configuration into its directive nodes. */
export function parseConfigTree(source, sourcePath = null) {
  const tree = new NginxLexer(source, sourcePath ?? '<conf>').parseDirectives(null);
  return sourcePath ? expandIncludes(tree, path.dirname(sourcePath)) : tree;
}

function scanDirectives(source, options = {}) {
  const sourcePath = options.sourcePath ?? null;
  return flattenDirectives(parseConfigTree(source, sourcePath));
}


/**
 * Classify flattened directives against the committed support catalog.
 *
 * Buckets:
 *   mapped      - catalog confirms the directive executes or is accepted, and
 *                 the importer can render it into typed TOML.
 *   accepted    - catalog says the runtime accepts/executes the directive but
 *                 the importer does not render it into the TOML draft (it is
 *                 not unsupported: nginx.conf loading still honors it), or the
 *                 catalog marks it accepted-but-not-enforced.
 *   unsupported - active context is rejected by the Rust engine (fail closed).
 *   blocked     - excluded from the product profile (notExecutableByRust).
 *   preserveOnly- include directives are expanded by the parser.
 */
function classify(directives) {
  const mapped = [];
  const accepted = [];
  const unsupported = [];
  const blocked = [];
  const preserveOnly = [];
  for (const item of directives) {
    if (item.name === 'include') {
      preserveOnly.push({ ...item, reason: 'include-resolution-runs-before-classification' });
      continue;
    }
    const { entry, context, inContext } = catalogEntryFor(item);
    if (!entry) {
      unsupported.push({ ...item, reason: 'directive is not in the nginx directive support catalog' });
      continue;
    }
    const classification = entry.classification;
    if (classification === 'excluded') {
      blocked.push({ ...item, reason: 'notExecutableByRust', catalog: entry.id });
      continue;
    }
    if (classification === 'unsupported-fail-closed') {
      unsupported.push({ ...item, reason: entry.diagnostics ?? 'unsupported in an active Rust context', catalog: entry.id });
      continue;
    }
    if (!inContext) {
      // Recognized by the runtime, but not in this nginx context: the Rust
      // engine's context check fails closed, so do not render it.
      unsupported.push({
        ...item,
        reason: `directive is supported only in ${(entry.supportedContexts ?? entry.contexts ?? []).join(', ')}; found in ${context}`,
        catalog: entry.id,
      });
      continue;
    }
    if (entry.importer?.mapped && entry.importer.tomlEnforced !== false) {
      mapped.push({ ...item, tomlPath: entry.importer.tomlPath, catalog: entry.id });
      continue;
    }
    if (entry.importer?.mapped) {
      // The typed TOML equivalent is itself accepted-but-unenforced
      // (server_toml.rs UNENFORCED_BEHAVIOR_TOML_KEYS). Rendering it would turn
      // one silent no-op into another, so keep the directive out of the draft
      // and report the migration consequence instead.
      accepted.push({
        ...item,
        catalog: entry.id,
        classification,
        tomlPath: entry.importer.tomlPath,
        reason: `no enforced equivalent: typed TOML key \`${entry.importer.tomlPath}\` is also accepted-but-unenforced; `
          + 'the nginx value is not rendered into the draft',
      });
      continue;
    }
    accepted.push({
      ...item,
      catalog: entry.id,
      classification,
      reason: classification === 'accepted-unenforced'
        ? (entry.migrationImpact ?? entry.diagnostics ?? 'accepted for nginx compatibility but not enforced')
        : 'executes when the nginx.conf is loaded directly; not rendered into the typed TOML draft',
    });
  }
  return { mapped, accepted, unsupported, blocked, preserveOnly };
}

function parseUpstreamTarget(args) {
  const target = { address: args[0] };
  for (const token of args.slice(1)) {
    if (token === 'backup') target.backup = true;
    else if (token === 'down') target.down = true;
    else if (token.startsWith('weight=')) target.weight = Number(token.slice('weight='.length));
    else if (token.startsWith('max_fails=')) target.maxFails = Number(token.slice('max_fails='.length));
    else if (token.startsWith('fail_timeout=')) target.failTimeout = token.slice('fail_timeout='.length);
  }
  return target;
}

function certFingerprint(cert) {
  return `${cert.certFile || ''}|${cert.certKeyFile || ''}|${cert.chainFile || ''}`;
}

const CERT_FILE_FIELDS = ['certFile', 'certKeyFile', 'chainFile'];

/**
 * Coverage key of a certificate reference (CERTIFICATE_SPEC.md sections 3.2
 * and 4.2): a `[http.certificates.<name>]` table is named after the inventory
 * directory its files live in. A certbot `live/<name>` directory is read as
 * the same kind of name; any other path has no derivable key.
 */
function coverageKeyOfCert(cert) {
  for (const field of CERT_FILE_FIELDS) {
    const value = cert[field];
    if (typeof value !== 'string') continue;
    let key = null;
    if (value.startsWith('certs://')) {
      key = value.slice('certs://'.length).split('/')[0];
    } else if (isCanonicalCertPath(value)) {
      key = value.slice(SDKWORK_CERT_ROOT.length + 1).split('/')[0];
    } else {
      key = /^\/etc\/letsencrypt\/live\/([^/]+)\//u.exec(value)?.[1] ?? null;
    }
    if (isCoverageKey(key)) return key;
  }
  return null;
}

/** Strip one layer of nginx quoting from a map key or value token. */
function unquoteMapToken(token) {
  const trimmed = String(token ?? '').trim();
  if (trimmed.length >= 2) {
    const first = trimmed[0];
    if ((first === '"' || first === "'") && trimmed.endsWith(first)) {
      return trimmed.slice(1, -1);
    }
  }
  return trimmed;
}

/**
 * Parse one nginx `map $source $result { … }` declaration into the typed
 * `[[http.maps]]` draft entry (the runtime executes this, unlike the legacy
 * string-array `map` key which stays accepted-but-unenforced).
 */
function parseMapDeclaration(item) {
  const args = item.statement.replace(/;$/u, '').split(/\s+/u).slice(1);
  const source = args[0];
  const result = args[1];
  if (!source?.startsWith('$') || !result?.startsWith('$')) {
    throw new Error('map requires `map $source $result { … }`');
  }
  const entry = { source, result, entries: [] };
  for (const raw of item.blockData ?? []) {
    const line = String(raw).trim().replace(/;$/u, '').trim();
    if (!line) continue;
    if (line === 'hostnames') {
      entry.hostnames = true;
      continue;
    }
    if (line === 'volatile') {
      throw new Error('map `volatile` is not supported by the execution subset');
    }
    const match = /^(\S+)\s+(.+)$/u.exec(line);
    if (!match) continue;
    const key = unquoteMapToken(match[1]);
    const value = unquoteMapToken(match[2]);
    if (key === 'default') entry.default = value;
    else entry.entries.push({ key, value });
  }
  return entry;
}

function buildDraft(mapped) {
  const draft = {
    schemaVersion: 1,
    kind: 'sdkwork.webserver.nginx-import.draft',
    profile: 'http-core-v1',
    main: {},
    http: {
      certificates: {},
      upstream: [],
      server: [],
      maps: [],
    },
    notes: [
      'Review mapped directives before promoting into deployments/webserver/server.*.toml.',
      'proxySetHeader values with supported $vars execute on the Rust data plane after materialize.',
      '^~ locations materialize as pathType prefix-exclusive; ~ / ~* as regex / regex-ignore-case; rewrite last|break|redirect|permanent executes with bounded internal redirects.',
      'allow/deny, limit_req(+limit_req_zone), and auth_basic(+auth_basic_user_file) map into typed TOML; include stays preserve-only (manual resolution).',
      'ssl_certificate/ssl_certificate_key under /etc/sdkwork/certs/<coverage-key>/ (or certs://) become [http.certificates."<coverage-key>"] named by that directory (CERTIFICATE_SPEC section 4.2); any other certificate path is named imported-cert-N and must move into the canonical inventory before activation.',
      'Directives whose typed TOML equivalent is itself accepted-but-unenforced are reported under `accepted`, never rendered as if enforced (server_toml.rs UNENFORCED_BEHAVIOR_TOML_KEYS).',
    ],
  };

  const serversById = new Map();
  const upstreamsById = new Map();
  const certByFingerprint = new Map();
  let certCounter = 0;
  let currentLocation = null;

  const ensureServer = (item) => {
    const id = item.serverBlockId;
    if (id == null) {
      throw new Error(`directive ${item.name} requires a server {} context`);
    }
    if (!serversById.has(id)) {
      const server = {
        listen: [],
        serverName: [],
        location: [],
        _blockId: id,
      };
      serversById.set(id, server);
      draft.http.server.push(server);
    }
    return serversById.get(id);
  };

  const ensureUpstream = (item) => {
    const id = item.upstreamBlockId;
    if (id == null) return null;
    if (!upstreamsById.has(id)) {
      const name = (item.upstreamHeader || 'upstream').split(/\s+/u)[1] || `upstream-${id}`;
      const upstream = { name, target: [], _blockId: id };
      upstreamsById.set(id, upstream);
      draft.http.upstream.push(upstream);
    }
    return upstreamsById.get(id);
  };

  const ensureLocation = (server, item) => {
    const header = item.locationHeader || 'location /';
    const match = header.replace(/^location\s+/u, '').trim() || '/';
    let location = server.location.find((loc) => loc.match === match);
    if (!location) {
      location = { match };
      server.location.push(location);
    }
    currentLocation = location;
    return location;
  };

  /** Fold `partial` into certificate `id`; a field already set to another file refuses the merge. */
  const mergeIntoCert = (id, partial) => {
    const existing = draft.http.certificates[id];
    const clashes = CERT_FILE_FIELDS.some(
      (field) => existing[field] !== undefined && partial[field] !== undefined
        && existing[field] !== partial[field],
    );
    if (clashes) return false;
    certByFingerprint.delete(certFingerprint(existing));
    Object.assign(existing, partial);
    certByFingerprint.set(certFingerprint(existing), id);
    return true;
  };

  /**
   * Resolve one `ssl_*` file reference to its certificate table. `preferredId`
   * is the server's current certificate, so a key/cert pair declared in either
   * nginx order lands in one table.
   */
  const ensureCertId = (partial, preferredId = null) => {
    const fp = certFingerprint(partial);
    if (certByFingerprint.has(fp) && fp !== '||') {
      return certByFingerprint.get(fp);
    }
    const coverageKey = coverageKeyOfCert(partial);
    // One coverage key is one certificate and a repeated file path is the same
    // reference; either merges onto an existing table. A shared key that names
    // a different file for the same field is a second certificate and stays apart.
    const candidates = new Set();
    if (preferredId !== null) candidates.add(preferredId);
    for (const id of certByFingerprint.values()) candidates.add(id);
    for (const id of candidates) {
      const existing = draft.http.certificates[id];
      if (!existing) continue;
      const sharesFile = CERT_FILE_FIELDS.some(
        (field) => partial[field] !== undefined && existing[field] === partial[field],
      );
      const sharesKey = coverageKey !== null && coverageKeyOfCert(existing) === coverageKey;
      if ((sharesFile || sharesKey) && mergeIntoCert(id, partial)) return id;
    }
    // The table name is the coverage key so the directory reference validates
    // (CERTIFICATE_SPEC.md section 4.2); a path outside every known layout has
    // no key to name it after.
    const id = coverageKey !== null && !(coverageKey in draft.http.certificates)
      ? coverageKey
      : `imported-cert-${++certCounter}`;
    draft.http.certificates[id] = { ...partial };
    certByFingerprint.set(certFingerprint(draft.http.certificates[id]), id);
    return id;
  };

  for (const item of mapped) {
    const args = item.statement.replace(/;$/u, '').split(/\s+/u).slice(1);

    if (item.name === 'user') draft.main.user = args.join(' ');
    else if (item.name === 'worker_processes') draft.main.workerProcesses = args[0];
    else if (item.name === 'pid') draft.main.pid = args[0];
    else if (item.name === 'error_log') draft.main.errorLog = args.join(' ');
    else if (item.name === 'worker_connections') {
      draft.main.events = draft.main.events || {};
      draft.main.events.workerConnections = Number(args[0]) || args[0];
    } else if (item.name === 'sendfile') draft.http.sendfile = args[0] !== 'off';
    else if (item.name === 'tcp_nopush') draft.http.tcpNopush = args[0] !== 'off';
    else if (item.name === 'tcp_nodelay') draft.http.tcpNodelay = args[0] !== 'off';
    else if (item.name === 'keepalive_timeout') draft.http.keepaliveTimeout = Number(args[0]) || args[0];
    else if (item.name === 'client_max_body_size') draft.http.clientMaxBodySize = args[0];
    else if (item.name === 'server_tokens') draft.http.serverTokens = args[0];
    else if (item.name === 'gzip') draft.http.gzip = args[0] !== 'off';
    else if (item.name === 'gzip_types') draft.http.gzipTypes = args;
    else if (item.name === 'limit_req_zone') {
      draft.http.limitReqZone = draft.http.limitReqZone || [];
      draft.http.limitReqZone.push(args.join(' '));
    } else if (item.name === 'map') {
      // A map block is one typed declaration whose body lines are data; never
      // classify body lines as directives. `[[http.maps]]` executes on the
      // runtime, so the CLI renders it instead of the legacy string-array key.
      draft.http.maps.push(parseMapDeclaration(item));
    } else if (item.name === 'least_conn' || item.name === 'ip_hash' || item.name === 'hash') {
      const upstream = ensureUpstream(item);
      if (upstream) {
        if (item.name === 'least_conn') upstream.loadBalancing = 'least-connections';
        else if (item.name === 'ip_hash') upstream.loadBalancing = 'ip-hash';
        else {
          upstream.loadBalancing = 'hash';
          upstream.hashKey = args.join(' ');
        }
      }
    } else if (item.name === 'keepalive' && item.upstreamBlockId != null) {
      const upstream = ensureUpstream(item);
      if (upstream) upstream.keepalive = Number(args[0]) || args[0];
    } else if (item.name === 'server' && item.upstreamBlockId != null) {
      const upstream = ensureUpstream(item);
      if (upstream) upstream.target.push(parseUpstreamTarget(args));
    } else if (item.name === 'listen') {
      ensureServer(item).listen.push(args.join(' '));
    } else if (item.name === 'server_name') {
      ensureServer(item).serverName.push(...args);
    } else if (item.name === 'http2') {
      ensureServer(item).http2 = args[0] !== 'off';
    } else if (
      item.name === 'ssl_certificate'
      || item.name === 'ssl_certificate_key'
      || item.name === 'ssl_trusted_certificate'
      || item.name === 'ssl_protocols'
      || item.name === 'ssl_prefer_server_ciphers'
      || item.name === 'ssl_session_cache'
      || item.name === 'ssl_stapling'
    ) {
      const server = ensureServer(item);
      server.tls = server.tls || {};
      const currentCert = () => (server.tls.cert ? draft.http.certificates[server.tls.cert] : null);
      if (item.name === 'ssl_certificate') {
        // A key declared before its certificate already owns the server's table.
        const current = currentCert();
        server.tls.cert = ensureCertId(
          { ...(current && !current.certFile ? current : {}), certFile: args[0] },
        );
      } else if (item.name === 'ssl_certificate_key') {
        server.tls.cert = ensureCertId({ ...currentCert(), certKeyFile: args[0] });
      } else if (item.name === 'ssl_trusted_certificate') {
        server.tls.cert = ensureCertId({ ...currentCert(), chainFile: args[0] });
      } else if (item.name === 'ssl_protocols') {
        server.tls.protocols = args;
      } else if (item.name === 'ssl_prefer_server_ciphers') {
        server.tls.preferServerCiphers = args[0] !== 'off';
      } else if (item.name === 'ssl_session_cache') {
        server.tls.sessionCache = args.join(' ');
      } else if (item.name === 'ssl_stapling') {
        server.tls.stapling = args[0] !== 'off';
        if (server.tls.cert && draft.http.certificates[server.tls.cert]) {
          draft.http.certificates[server.tls.cert].ocspStapling = server.tls.stapling;
        }
      }
    } else if (
      item.name === 'proxy_pass'
      || item.name === 'root'
      || item.name === 'alias'
      || item.name === 'return'
      || item.name === 'try_files'
      || item.name === 'index'
      || item.name === 'rewrite'
      || item.name === 'add_header'
      || item.name === 'allow'
      || item.name === 'deny'
      || item.name === 'limit_req'
      || item.name === 'auth_basic'
      || item.name === 'auth_basic_user_file'
    ) {
      const server = ensureServer(item);
      const location = ensureLocation(server, item);
      if (item.name === 'proxy_pass') location.proxyPass = args[0];
      if (item.name === 'root') location.root = args[0];
      if (item.name === 'alias') location.alias = args[0];
      if (item.name === 'try_files') location.tryFiles = args;
      if (item.name === 'index') location.index = args;
      if (item.name === 'rewrite') {
        location.rewrite = location.rewrite || [];
        location.rewrite.push(args.join(' '));
      }
      if (item.name === 'add_header') {
        location.addHeader = location.addHeader || [];
        location.addHeader.push(args.join(' '));
      }
      if (item.name === 'allow') {
        location.allow = location.allow || [];
        location.allow.push(args.join(' '));
      }
      if (item.name === 'deny') {
        location.deny = location.deny || [];
        location.deny.push(args.join(' '));
      }
      if (item.name === 'limit_req') {
        location.limitReq = location.limitReq || [];
        location.limitReq.push(args.join(' '));
      }
      if (item.name === 'auth_basic') {
        location.authBasic = args.join(' ').replace(/^"|"$/g, '');
      }
      if (item.name === 'auth_basic_user_file') {
        location.authBasicUserFile = args[0];
      }
      if (item.name === 'return') {
        location.returnStatus = Number(args[0]);
        if (args.length > 1) location.returnBody = args.slice(1).join(' ');
      }
    } else if (
      item.name === 'proxy_set_header'
      || item.name === 'proxy_http_version'
      || item.name === 'proxy_buffering'
      || item.name === 'proxy_read_timeout'
      || item.name === 'proxy_connect_timeout'
      || item.name === 'proxy_send_timeout'
    ) {
      const server = ensureServer(item);
      const location = ensureLocation(server, item);
      if (item.name === 'proxy_set_header') {
        location.proxySetHeader = location.proxySetHeader || [];
        location.proxySetHeader.push(args.join(' '));
      } else {
        const key = {
          proxy_http_version: 'proxyHttpVersion',
          proxy_buffering: 'proxyBuffering',
          proxy_read_timeout: 'proxyReadTimeout',
          proxy_connect_timeout: 'proxyConnectTimeout',
          proxy_send_timeout: 'proxySendTimeout',
        }[item.name];
        let value = args[0];
        if (item.name === 'proxy_buffering') value = args[0] !== 'off';
        location[key] = value;
      }
    }
  }

  // Drop internal bookkeeping fields from published draft.
  for (const server of draft.http.server) delete server._blockId;
  for (const upstream of draft.http.upstream) delete upstream._blockId;

  return draft;
}

function tomlQuote(value) {
  return JSON.stringify(String(value));
}

function tomlInlineArray(values) {
  return `[${values.map(tomlQuote).join(', ')}]`;
}

function emitToml(draft, options = {}) {
  const lines = [];
  lines.push('# Generated by tools/import-nginx-conf.mjs -- review before promoting.');
  lines.push('# SDKWORK_WEBSERVER_SPEC.md layout v3 draft from nginx.conf import.');
  lines.push('specVersion = 1');
  lines.push('kind = "sdkwork.webserver.server"');
  lines.push(`id = ${tomlQuote(options.id || 'imported-webserver')}`);
  lines.push('description = "Draft imported from nginx.conf; not an activation snapshot"');
  lines.push('');
  lines.push('[nginx]');
  lines.push('enabled = true');
  lines.push('profile = "http-core-v1"');
  lines.push('unknownDirectivePolicy = "error"');
  lines.push('strict = true');
  lines.push('confFile = "nginx.conf"');
  lines.push('');

  const main = draft.main || {};
  lines.push('[main]');
  if (main.user) lines.push(`user = ${tomlQuote(main.user)}`);
  if (main.workerProcesses) lines.push(`workerProcesses = ${tomlQuote(main.workerProcesses)}`);
  if (main.pid) lines.push(`pid = ${tomlQuote(main.pid)}`);
  if (main.errorLog) lines.push(`errorLog = ${tomlQuote(main.errorLog)}`);
  if (main.events?.workerConnections != null) {
    lines.push('');
    lines.push('[main.events]');
    lines.push(`workerConnections = ${Number(main.events.workerConnections)}`);
  }

  const http = draft.http || {};
  lines.push('');
  lines.push('[http]');
  if (http.sendfile != null) lines.push(`sendfile = ${http.sendfile}`);
  if (http.tcpNopush != null) lines.push(`tcpNopush = ${http.tcpNopush}`);
  if (http.tcpNodelay != null) lines.push(`tcpNodelay = ${http.tcpNodelay}`);
  if (http.keepaliveTimeout != null) lines.push(`keepaliveTimeout = ${Number(http.keepaliveTimeout)}`);
  if (http.clientMaxBodySize) lines.push(`clientMaxBodySize = ${tomlQuote(http.clientMaxBodySize)}`);
  if (http.serverTokens) lines.push(`serverTokens = ${tomlQuote(http.serverTokens)}`);
  if (http.gzip != null) lines.push(`gzip = ${http.gzip}`);
  if (http.gzipTypes?.length) lines.push(`gzipTypes = ${tomlInlineArray(http.gzipTypes)}`);
  if (http.limitReqZone?.length) lines.push(`limitReqZone = ${tomlInlineArray(http.limitReqZone)}`);

  for (const map of http.maps || []) {
    lines.push('');
    lines.push('[[http.maps]]');
    lines.push(`source = ${tomlQuote(map.source)}`);
    lines.push(`result = ${tomlQuote(map.result)}`);
    if (map.hostnames) lines.push('hostnames = true');
    if (map.default != null) lines.push(`default = ${tomlQuote(map.default)}`);
    for (const entry of map.entries || []) {
      lines.push('');
      lines.push('[[http.maps.entries]]');
      lines.push(`key = ${tomlQuote(entry.key)}`);
      lines.push(`value = ${tomlQuote(entry.value)}`);
    }
  }

  for (const [certId, cert] of Object.entries(http.certificates || {})) {
    lines.push('');
    // A coverage key contains dots, so it is emitted as a quoted table key.
    lines.push(`[http.certificates.${/^[A-Za-z0-9_-]+$/u.test(certId) ? certId : tomlQuote(certId)}]`);
    if (cert.certFile) lines.push(`certFile = ${tomlQuote(cert.certFile)}`);
    if (cert.certKeyFile) lines.push(`certKeyFile = ${tomlQuote(cert.certKeyFile)}`);
    if (cert.chainFile) lines.push(`chainFile = ${tomlQuote(cert.chainFile)}`);
    if (cert.ocspStapling != null) lines.push(`ocspStapling = ${cert.ocspStapling}`);
  }

  for (const upstream of http.upstream || []) {
    lines.push('');
    lines.push('[[http.upstream]]');
    lines.push(`name = ${tomlQuote(upstream.name)}`);
    if (upstream.loadBalancing) lines.push(`loadBalancing = ${tomlQuote(upstream.loadBalancing)}`);
    if (upstream.hashKey) lines.push(`hashKey = ${tomlQuote(upstream.hashKey)}`);
    if (upstream.keepalive != null) lines.push(`keepalive = ${Number(upstream.keepalive)}`);
    for (const target of upstream.target || []) {
      lines.push('');
      lines.push('[[http.upstream.target]]');
      lines.push(`address = ${tomlQuote(target.address)}`);
      if (target.weight != null) lines.push(`weight = ${Number(target.weight)}`);
      if (target.maxFails != null) lines.push(`maxFails = ${Number(target.maxFails)}`);
      if (target.failTimeout) lines.push(`failTimeout = ${tomlQuote(target.failTimeout)}`);
      if (target.backup) lines.push('backup = true');
      if (target.down) lines.push('down = true');
    }
  }

  for (const server of http.server || []) {
    lines.push('');
    lines.push('[[http.server]]');
    if (server.listen?.length) lines.push(`listen = ${tomlInlineArray(server.listen)}`);
    if (server.serverName?.length) lines.push(`serverName = ${tomlInlineArray(server.serverName)}`);
    if (server.http2 != null) lines.push(`http2 = ${server.http2}`);
    if (server.tls) {
      lines.push('');
      lines.push('[http.server.tls]');
      if (server.tls.cert) lines.push(`cert = ${tomlQuote(server.tls.cert)}`);
      if (server.tls.protocols?.length) lines.push(`protocols = ${tomlInlineArray(server.tls.protocols)}`);
      if (server.tls.preferServerCiphers != null) {
        lines.push(`preferServerCiphers = ${server.tls.preferServerCiphers}`);
      }
      if (server.tls.sessionCache) lines.push(`sessionCache = ${tomlQuote(server.tls.sessionCache)}`);
      if (server.tls.stapling != null) lines.push(`stapling = ${server.tls.stapling}`);
    }
    for (const location of server.location || []) {
      lines.push('');
      lines.push('[[http.server.location]]');
      lines.push(`match = ${tomlQuote(location.match)}`);
      if (location.proxyPass) lines.push(`proxyPass = ${tomlQuote(location.proxyPass)}`);
      if (location.root) lines.push(`root = ${tomlQuote(location.root)}`);
      if (location.alias) lines.push(`alias = ${tomlQuote(location.alias)}`);
      if (location.tryFiles?.length) lines.push(`tryFiles = ${tomlInlineArray(location.tryFiles)}`);
      if (location.index?.length) lines.push(`index = ${tomlInlineArray(location.index)}`);
      if (location.returnStatus != null) lines.push(`returnStatus = ${Number(location.returnStatus)}`);
      if (location.returnBody) lines.push(`returnBody = ${tomlQuote(location.returnBody)}`);
      if (location.proxySetHeader?.length) {
        lines.push(`proxySetHeader = ${tomlInlineArray(location.proxySetHeader)}`);
      }
      if (location.proxyHttpVersion) lines.push(`proxyHttpVersion = ${tomlQuote(location.proxyHttpVersion)}`);
      if (location.proxyBuffering != null) lines.push(`proxyBuffering = ${location.proxyBuffering}`);
      if (location.proxyReadTimeout) lines.push(`proxyReadTimeout = ${tomlQuote(location.proxyReadTimeout)}`);
      if (location.proxyConnectTimeout) {
        lines.push(`proxyConnectTimeout = ${tomlQuote(location.proxyConnectTimeout)}`);
      }
      if (location.proxySendTimeout) lines.push(`proxySendTimeout = ${tomlQuote(location.proxySendTimeout)}`);
      if (location.rewrite?.length) lines.push(`rewrite = ${tomlInlineArray(location.rewrite)}`);
      if (location.addHeader?.length) lines.push(`addHeader = ${tomlInlineArray(location.addHeader)}`);
      if (location.allow?.length) lines.push(`allow = ${tomlInlineArray(location.allow)}`);
      if (location.deny?.length) lines.push(`deny = ${tomlInlineArray(location.deny)}`);
      if (location.limitReq?.length) lines.push(`limitReq = ${tomlInlineArray(location.limitReq)}`);
      if (location.authBasic) lines.push(`authBasic = ${tomlQuote(location.authBasic)}`);
      if (location.authBasicUserFile) {
        lines.push(`authBasicUserFile = ${tomlQuote(location.authBasicUserFile)}`);
      }
    }
  }

  lines.push('');
  return `${lines.join('\n')}\n`;
}

function readNginxEnabled(moduleRoot) {
  const commonPath = path.join(moduleRoot, 'deployments', 'webserver', 'server.common.toml');
  if (!fs.existsSync(commonPath)) {
    return { enabled: false, reason: 'missing deployments/webserver/server.common.toml' };
  }
  const doc = parseTomlSubset(fs.readFileSync(commonPath, 'utf8'));
  const retired = retiredNginxActivationBlock(doc);
  if (retired.blocked) {
    return { enabled: false, reason: retired.reason };
  }
  const enabled = doc.nginx?.enabled !== false;
  return { enabled, reason: enabled ? 'nginx.enabled=true' : 'nginx.enabled=false' };
}

/**
 * Parse emitted review TOML and run the typed server.toml validator.
 * Sidecar W16 layout checks are out of scope for a draft file.
 */
function validateEmittedToml(tomlText) {
  const doc = parseTomlSubset(tomlText, 'import.server.toml');
  return validateWebserverToml(doc);
}

function main() {
  const args = parseArgs(process.argv);
  if (args.help || !args.conf) {
    process.stdout.write(
      'Usage: node tools/import-nginx-conf.mjs --conf <nginx.conf> [--module-root <path>] [--write-draft <out.json>] [--write-toml <out.toml>] [--validate]\n',
    );
    process.exit(args.help ? 0 : 2);
  }
  const confPath = path.resolve(args.conf);
  if (!fs.existsSync(confPath)) {
    throw new Error(`conf not found: ${confPath}`);
  }
  const nginx = readNginxEnabled(args.moduleRoot);
  const directives = scanDirectives(fs.readFileSync(confPath, 'utf8'), { sourcePath: confPath });
  const classified = classify(directives);
  const draft = buildDraft(classified.mapped);
  if (args.writeDraft) {
    fs.mkdirSync(path.dirname(args.writeDraft), { recursive: true });
    fs.writeFileSync(args.writeDraft, `${JSON.stringify(draft, null, 2)}\n`);
  }
  let tomlFile = null;
  let tomlText = null;
  if (args.writeToml || args.validate) {
    tomlText = emitToml(draft);
  }
  if (args.writeToml) {
    tomlFile = args.writeToml;
    fs.mkdirSync(path.dirname(tomlFile), { recursive: true });
    fs.writeFileSync(tomlFile, tomlText);
  }
  let validation = null;
  if (args.validate) {
    validation = validateEmittedToml(tomlText);
  }
  const report = {
    schemaVersion: 1,
    kind: 'sdkwork.webserver.nginx-import.classify',
    confFile: confPath,
    moduleRoot: args.moduleRoot,
    nginx: nginx,
    draftFile: args.writeDraft,
    tomlFile,
    validation,
    counts: {
      total: directives.length,
      mapped: classified.mapped.length,
      accepted: classified.accepted.length,
      unsupported: classified.unsupported.length,
      blocked: classified.blocked.length,
      preserveOnly: classified.preserveOnly.length,
      draftServers: draft.http.server.length,
      draftLocations: draft.http.server.reduce((n, s) => n + (s.location?.length || 0), 0),
      draftUpstreams: draft.http.upstream.length,
      draftCertificates: Object.keys(draft.http.certificates || {}).length,
    },
    accepted: classified.accepted,
    unsupported: classified.unsupported,
    blocked: classified.blocked,
    preserveOnly: classified.preserveOnly,
    activationAllowed: nginx.enabled
      && classified.blocked.length === 0
      && classified.unsupported.length === 0
      && (!validation || validation.errors.length === 0),
    nextSteps: nginx.enabled
      ? [
          classified.accepted.length > 0
            ? `Review the ${classified.accepted.length} accepted directive(s): they load but are not rendered into the draft, or are accepted-but-unenforced; configure explicit typed TOML where behavior matters.`
            : 'No accepted-but-unrendered directives were found.',
          args.writeToml
            ? `Review draft TOML at ${args.writeToml}; promote into deployments/webserver/ only after validation.`
            : 'Re-run with --write-toml <path> to emit a reviewable server.toml draft.',
          'Re-run with --validate to check the emitted draft against SDKWORK_WEBSERVER_SPEC.md.',
          'Run pnpm check:webserver-toml after promoting typed TOML into the layout.',
        ]
      : [
          'Set [nginx].enabled = true before import activation.',
          'Or keep nginx.enabled=false and migrate by hand into typed TOML only.',
        ],
  };
  process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  if (!nginx.enabled) process.exitCode = 3;
  else if (!report.activationAllowed) process.exitCode = 4;
}

export {
  buildDraft,
  classify,
  emitToml,
  readNginxEnabled,
  scanDirectives,
  validateEmittedToml,
};

const isDirectRun = process.argv[1]
  && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);

if (isDirectRun) {
  try {
    main();
  } catch (error) {
    process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
    process.exit(1);
  }
}
