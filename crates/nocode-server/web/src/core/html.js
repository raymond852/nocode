// @ts-check
// htm 绑定 preact：不需要 JSX 转译。
import { Component, h, render } from "preact";
import htm from "htm";

export const html = htm.bind(h);
export { render };

/**
 * 浅比较 props，相同时跳过重绘。
 * @template P
 * @param {(props:P)=>any} view
 * @returns {any}
 */
export function memo(view) {
  return class Memo extends Component {
    /** @param {any} next */
    shouldComponentUpdate(next) {
      const current = /** @type {any} */ (this.props);
      const keys = Object.keys(next);
      return keys.length !== Object.keys(current).length || keys.some((key) => next[key] !== current[key]);
    }

    render() {
      return h(/** @type {any} */ (view), this.props);
    }
  };
}
