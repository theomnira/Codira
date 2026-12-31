// The module `shapes.d.ts` describes.
export const VERSION = "1.0";
export class Counter {
  #total = 0;
  constructor(name) {
    this.name = name;
  }
  get total() {
    return this.#total;
  }
  add(by) {
    this.#total += by;
  }
}
export const midpoint = (a, b) => ({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });
export const totalSize = (tree) => tree.children.reduce((sum, child) => sum + totalSize(child), tree.size);
export const shout = (text, mode) => (mode === "loud" ? text.toUpperCase() + "!" : text);
export const split = (text) => text.split(" ");
export const find = () => undefined;
export const doubleLater = async (x) => x * 2;
export const join = (parts, options = {}) => {
  const joined = parts.slice(0, options.limit ?? parts.length).join(options.sep ?? "+");
  options.onPart?.(joined);
  return (options.tag ?? "") + joined;
};
