export interface MetricSample {
  name: string;
  labels: Readonly<Record<string, string>>;
  value: number;
}

export interface MetricFamily {
  name: string;
  type: string;
  help: string;
  samples: MetricSample[];
}

export interface HistogramBucket {
  le: string;
  count: number;
}

/** Parses the Prometheus text exposition format into metric families. */
export function parsePrometheus(text: string): MetricFamily[] {
  const families = new Map<string, MetricFamily>();
  const ensure = (name: string): MetricFamily => {
    const existing = families.get(name);
    if (existing) {
      return existing;
    }
    const family: MetricFamily = { name, type: 'untyped', help: '', samples: [] };
    families.set(name, family);
    return family;
  };

  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (line.length === 0) {
      continue;
    }
    if (line.startsWith('# HELP ')) {
      const rest = line.slice('# HELP '.length);
      const space = rest.indexOf(' ');
      const name = space < 0 ? rest : rest.slice(0, space);
      ensure(name).help = space < 0 ? '' : rest.slice(space + 1);
      continue;
    }
    if (line.startsWith('# TYPE ')) {
      const rest = line.slice('# TYPE '.length);
      const space = rest.indexOf(' ');
      const name = space < 0 ? rest : rest.slice(0, space);
      ensure(name).type = space < 0 ? 'untyped' : rest.slice(space + 1).trim();
      continue;
    }
    if (line.startsWith('#')) {
      continue;
    }

    const sample = parseSample(line);
    if (!sample) {
      continue;
    }

    let familyName = sample.name;
    let bestLength = -1;
    for (const name of families.keys()) {
      if (
        (sample.name === name || sample.name.startsWith(`${name}_`)) &&
        name.length > bestLength
      ) {
        familyName = name;
        bestLength = name.length;
      }
    }
    ensure(familyName).samples.push(sample);
  }

  return [...families.values()];
}

export function findFamily(families: MetricFamily[], name: string): MetricFamily | null {
  return families.find((family) => family.name === name) ?? null;
}

/** Sums all labeled series of a counter. */
export function counterTotal(families: MetricFamily[], name: string): number {
  const family = findFamily(families, name);
  if (!family) {
    return 0;
  }
  return family.samples
    .filter((sample) => sample.name === name)
    .reduce((sum, sample) => sum + sample.value, 0);
}

export function gaugeValue(families: MetricFamily[], name: string): number {
  const family = findFamily(families, name);
  return family?.samples.find((sample) => sample.name === name)?.value ?? 0;
}

/** Returns cumulative histogram buckets ordered by upper bound. */
export function histogramBuckets(
  families: MetricFamily[],
  name: string,
): HistogramBucket[] {
  const family = findFamily(families, name);
  if (!family) {
    return [];
  }
  return family.samples
    .filter((sample) => sample.name === `${name}_bucket`)
    .map((sample) => ({ le: sample.labels['le'] ?? '+Inf', count: sample.value }))
    .sort((left, right) => bound(left.le) - bound(right.le));
}

/** Builds an SVG path for a small sparkline from a numeric series. */
export function sparklinePath(
  values: number[],
  width = 120,
  height = 32,
  padding = 2,
): string {
  if (values.length === 0) {
    return '';
  }
  const min = Math.min(...values);
  const max = Math.max(...values);
  const span = max - min;
  const usableWidth = width - padding * 2;
  const usableHeight = height - padding * 2;
  const point = (value: number, index: number): { x: number; y: number } => ({
    x:
      values.length === 1
        ? padding
        : padding + (index * usableWidth) / (values.length - 1),
    y:
      span === 0
        ? height / 2
        : height - padding - ((value - min) / span) * usableHeight,
  });

  if (values.length === 1) {
    const only = point(values[0], 0);
    return `M ${round(only.x)} ${round(only.y)} L ${round(width - padding)} ${round(only.y)}`;
  }

  return values
    .map((value, index) => {
      const { x, y } = point(value, index);
      return `${index === 0 ? 'M' : 'L'} ${round(x)} ${round(y)}`;
    })
    .join(' ');
}

function parseSample(line: string): MetricSample | null {
  const match = /^([a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{(.*)\})?\s+(\S+)/.exec(line);
  if (!match) {
    return null;
  }
  const value = Number.parseFloat(match[3]);
  if (!Number.isFinite(value)) {
    return null;
  }
  return {
    name: match[1],
    labels: parseLabels(match[2] ?? ''),
    value,
  };
}

function parseLabels(source: string): Record<string, string> {
  const labels: Record<string, string> = {};
  const pattern = /([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"/g;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(source)) !== null) {
    labels[match[1]] = match[2].replace(/\\(["\\n])/g, (_all, escaped: string) =>
      escaped === 'n' ? '\n' : escaped,
    );
  }
  return labels;
}

function bound(le: string): number {
  if (le === '+Inf') {
    return Number.POSITIVE_INFINITY;
  }
  const parsed = Number(le);
  return Number.isFinite(parsed) ? parsed : Number.POSITIVE_INFINITY;
}

function round(value: number): number {
  return Math.round(value * 100) / 100;
}
