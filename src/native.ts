/**
 * Loader and boundary for the Rust image engine.
 *
 * The engine is not optional. There is no JavaScript fallback here — a
 * missing binary is a hard failure with an actionable message, never a silent
 * degradation that lets one deployment behave differently from another.
 *
 * This module is also where the API's discriminated union is flattened into
 * the shape napi-rs can carry, and where the engine's `CODE: message` becomes
 * a coded error. Both translations live here so neither leaks outward.
 */

import { arch, platform } from "node:process";
import { fromEngine } from "./engineErrors.js";
import { E_PRISM_NATIVE_REQUIRED } from "./errors.js";
import type {
	JsLimits,
	JsOperation,
	JsOutput,
	JsQrOptions,
} from "./native/generated.js";
import type { Limits, Metadata, Operation, OutputOptions } from "./types.js";
import {
	hasFunctions,
	loadNativeBinary,
	muslHint,
	outdatedNodeFix,
	supportedTargets,
} from "./vendor/nativeBinary.js";

/**
 * The npm name the platform packages derive from: `@c9up/prism-<suffix>`,
 * one per target, each an optional dependency pinned to this version.
 */
const PACKAGE_NAME = "@c9up/prism";

/**
 * What this package calls on the engine, typed as the Rust declares it.
 *
 * Derived from the generated file — written by `pnpm build:napi-types` from
 * napi-derive's own `type-def` output — rather than restated here, where
 * nothing would notice a `pub fn` changing its signature.
 */
const NATIVE_CALLS = [
	"inspect",
	"openedPath",
	"process",
	"qrImage",
	"qrSvg",
	"qrSwissMatrix",
] as const;

type NativePrism = Pick<
	typeof import("./native/generated.js"),
	(typeof NATIVE_CALLS)[number]
>;

/** What the package calls, checked at load: a stale binary loads just as well. */
function isNativePrism(value: unknown): value is NativePrism {
	return hasFunctions(value, NATIVE_CALLS);
}

const attempt = loadNativeBinary(isNativePrism, NATIVE_CALLS, {
	packageName: PACKAGE_NAME,
});

export function isNativeAvailable(): boolean {
	return attempt.loaded;
}

/**
 * What to do about a missing engine, phrased for whoever has to fix it.
 *
 * An application installs the platform package; a checkout of prism builds
 * the local binary. The load error itself is not in here: it names paths on
 * the host, so it travels as the refusal's `cause` instead of its message.
 */
function remedy(
	suffix: string | undefined,
	platformPackage: string | undefined,
): string {
	if (suffix === undefined) {
		return `no prebuilt binary for ${platform}-${arch}; prism ships one for ${supportedTargets().join(", ")}.`;
	}
	if (platformPackage === undefined) {
		return `index.${suffix}.node failed to load. Rebuild it: cd packages/prism && pnpm build:napi`;
	}
	const outdatedNode = outdatedNodeFix();
	if (outdatedNode !== undefined) return outdatedNode;
	return (
		`install ${platformPackage} at the exact version of ${PACKAGE_NAME}: it is the optional dependency that carries the ${suffix} binary, ` +
		"and an install that omits optional dependencies skips it. " +
		`In a checkout of prism, build it instead: pnpm build:napi.${muslHint()}`
	);
}

/** The engine, or a refusal naming the fix, with the load error as its cause. */
function engine(): NativePrism {
	if (attempt.loaded) return attempt.binary;
	throw new E_PRISM_NATIVE_REQUIRED(
		[remedy(attempt.suffix, attempt.platformPackage)],
		{ cause: attempt.cause },
	);
}

function limitsOf(limits: Limits | undefined): JsLimits | undefined {
	if (!limits) return undefined;
	return {
		maxPixels: limits.maxPixels,
		maxBytes: limits.maxBytes,
		maxMemory: limits.maxMemory,
		allowedFormats: limits.allowedFormats
			? [...limits.allowedFormats]
			: undefined,
	};
}

/**
 * A pixel dimension, checked before it reaches the boundary.
 *
 * napi converts a JavaScript number to a `u32` modulo 2^32: `-1` arrives as
 * 4294967295, `1e10` as some other number entirely, `NaN` as 0. A size that
 * came from a query string has to be refused here, as written, rather than
 * reach the engine as something nobody asked for.
 */
function dimension(
	kind: string,
	field: string,
	value: number | undefined,
): number | undefined {
	if (value === undefined) return undefined;
	if (!Number.isInteger(value) || value < 0 || value > 0xffff_ffff) {
		throw new Error(
			`INVALID_OPERATION: "${kind}".${field} must be a whole number of pixels between 0 and 4294967295, got ${value}`,
		);
	}
	return value;
}

/**
 * An option, refused unless it is an integer in range — sharp's rule.
 * Clamped instead, `NaN` would reach the engine as whatever napi makes of it.
 */
function integerIn(
	name: string,
	value: number | undefined,
	low: number,
	high: number,
): number | undefined {
	if (value === undefined) return undefined;
	if (!Number.isInteger(value) || value < low || value > high) {
		throw new Error(
			`INVALID_OPERATION: ${name} must be an integer between ${low} and ${high}, got ${value}`,
		);
	}
	return value;
}

/**
 * The largest contrast step a sharpen threshold can mean: a 16-bit channel's
 * full range. Anything above it sharpens nothing.
 */
const SHARPEN_THRESHOLD_MAX = 65_535;

/**
 * Flatten one operation for the boundary.
 *
 * Exhaustive by construction: the `kind` switch returns from every arm, so a
 * variant added to the union without a case here fails to typecheck rather
 * than silently reaching the engine as an unknown kind.
 */
function flatten(operation: Operation): JsOperation {
	switch (operation.kind) {
		case "resize":
			return {
				kind: "resize",
				width: dimension("resize", "width", operation.width),
				height: dimension("resize", "height", operation.height),
				fit: operation.fit,
			};
		case "crop":
			return {
				kind: "crop",
				x: operation.x,
				y: operation.y,
				width: dimension("crop", "width", operation.width),
				height: dimension("crop", "height", operation.height),
			};
		case "rotate":
			return {
				kind: "rotate",
				// Any whole number: the engine normalises it and refuses one
				// that is not a right angle.
				degrees: integerIn(
					"rotate.degrees",
					operation.degrees,
					-0x8000_0000,
					0x7fff_ffff,
				),
			};
		case "flip":
			return { kind: "flip", axis: operation.axis };
		case "composite":
			return {
				kind: "composite",
				image: operation.image,
				x: operation.x,
				y: operation.y,
				opacity: operation.opacity,
			};
		case "watermarkText":
			return {
				kind: "watermarkText",
				text: operation.text,
				font: operation.font,
				size: operation.size,
				color: operation.color,
				x: operation.x,
				y: operation.y,
			};
		case "thumbnail":
			return {
				kind: "thumbnail",
				width: dimension("thumbnail", "width", operation.width),
				height: dimension("thumbnail", "height", operation.height),
				exact: operation.exact,
			};
		case "blur":
			return { kind: "blur", sigma: operation.sigma };
		case "fastBlur":
			return { kind: "fastBlur", sigma: operation.sigma };
		case "sharpen":
			return {
				kind: "sharpen",
				sigma: operation.sigma,
				threshold: integerIn(
					"sharpen.threshold",
					operation.threshold,
					0,
					SHARPEN_THRESHOLD_MAX,
				),
			};
		case "brighten":
			return { kind: "brighten", value: operation.value };
		case "contrast":
			return { kind: "contrast", value: operation.value };
		case "hueRotate":
			return { kind: "hueRotate", value: operation.value };
		case "invert":
			return { kind: "invert" };
		case "grayscale":
			return { kind: "grayscale" };
		case "filter3x3":
			return { kind: "filter3x3", kernel: [...operation.kernel] };
		case "convertColorSpace":
			return {
				kind: "convertColorSpace",
				to: operation.to,
				from: operation.from,
			};
	}
}

/** Read an image's header. Synchronous: it never allocates a pixel buffer. */
export function inspectNative(bytes: Buffer, limits?: Limits): Metadata {
	const loaded = engine();
	try {
		return loaded.inspect(bytes, limitsOf(limits));
	} catch (error) {
		throw fromEngine(error);
	}
}

/**
 * Run a pipeline on a worker thread.
 *
 * One crossing for the whole pipeline, not one per operation: a resize
 * followed by a watermark decodes and encodes once, and the event loop never
 * waits on the resampling.
 */
export async function processNative(
	input: Buffer,
	operations: readonly Operation[],
	output: OutputOptions,
	limits?: Limits,
	autoOrient?: boolean,
): Promise<Buffer> {
	const loaded = engine();
	try {
		const spec: JsOutput = {
			format: output.format,
			quality: integerIn("quality", output.quality, 1, 100),
			background: output.background,
			depth: output.depth,
			effort: integerIn("effort", output.effort, 0, 9),
		};
		return await loaded.process(
			input,
			operations.map(flatten),
			spec,
			limitsOf(limits),
			autoOrient,
		);
	} catch (error) {
		throw fromEngine(error);
	}
}

/** A QR code as an SVG document. */
export async function qrSvgNative(
	text: string,
	options: JsQrOptions,
): Promise<string> {
	const loaded = engine();
	try {
		return await loaded.qrSvg(text, options);
	} catch (error) {
		throw fromEngine(error);
	}
}

/** A QR code as an image, encoded on a worker thread. */
export async function qrImageNative(
	text: string,
	format: string,
	options: JsQrOptions,
	quality?: number,
): Promise<Buffer> {
	const loaded = engine();
	try {
		return await loaded.qrImage(text, format, options, quality);
	} catch (error) {
		throw fromEngine(error);
	}
}

/**
 * A QR-bill payload's module matrix. Synchronous: at most 997 bytes, and
 * the bill is built synchronously around it.
 */
export function qrSwissMatrixNative(payload: string): {
	size: number;
	modules: Uint8Array;
} {
	const loaded = engine();
	try {
		return loaded.qrSwissMatrix(payload);
	} catch (error) {
		throw fromEngine(error);
	}
}

/**
 * The path of the file behind an open descriptor, as the system names it now,
 * or `undefined` where native code cannot ask (Linux answers through procfs,
 * which the caller reads). Never a guess: an unknown is `undefined`.
 */
export function openedPathNative(fd: number): string | undefined {
	return engine().openedPath(fd) ?? undefined;
}
