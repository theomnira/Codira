export declare const VERSION: string;
export type Mode = "quiet" | "loud";
export interface Point { x: number; y: number }
export interface Tree { size: number; children: Tree[] }
/** Counts under a name. */
export declare class Counter {
  constructor(name: string);
  readonly name: string;
  readonly total: number;
  add(by: number): void;
}
export function midpoint(a: Point, b: Point): Point;
export function totalSize(tree: Tree): number;
export function shout(text: string, mode: Mode): string;
export function split(text: string): string[];
export function find(key: string): number | undefined;
export function doubleLater(x: number): Promise<number>;
export interface Options {
  sep?: string;
  limit?: number;
  readonly tag: string | null;
  onPart?: (part: string) => void;
}
export function join(parts: string[], options?: Options): string;
