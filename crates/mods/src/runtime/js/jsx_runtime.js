'use strict';
(function () {
  const Fragment = Symbol('Fragment');

  function flatten(value, out) {
    if (value === null || value === undefined || value === false || value === true) {
      return;
    }
    if (Array.isArray(value)) {
      for (let index = 0; index < value.length; index++) {
        flatten(value[index], out);
      }
      return;
    }
    out.push(value);
  }

  function textOf(children, element) {
    let text = '';
    for (let index = 0; index < children.length; index++) {
      const child = children[index];
      if (typeof child === 'string') {
        text += child;
      } else if (typeof child === 'number' || typeof child === 'bigint') {
        text += String(child);
      } else {
        throw new TypeError("h('" + element + "', ...): children must be strings or numbers");
      }
    }
    return text;
  }

  function componentProps(props, children) {
    const result = {};
    if (props !== null && props !== undefined) {
      if (typeof props !== 'object') {
        throw new TypeError('h(Component, ...): props must be an object');
      }
      for (const key of Object.keys(props)) {
        result[key] = props[key];
      }
    }
    if (children.length === 1) {
      result.children = children[0];
    } else if (children.length > 1) {
      result.children = children;
    }
    return result;
  }

  function h(type, props, ...children) {
    const flat = [];
    for (let index = 0; index < children.length; index++) {
      flatten(children[index], flat);
    }

    if (type === Fragment) {
      return flat;
    }
    if (typeof type === 'function') {
      return type(componentProps(props, flat));
    }
    if (typeof type !== 'string') {
      throw new TypeError('h(type, ...): type must be an element name, Fragment or a component function');
    }

    const options = (props !== null && typeof props === 'object') ? props : {};

    if (type === 'text') {
      return $.ui.text(textOf(flat, 'text'), options.style);
    }
    if (type === 'box') {
      return $.ui.box({ title: options.title }, flat);
    }
    if (type === 'button') {
      if (flat.length === 0) {
        throw new TypeError("h('button', ...): a button needs a label child");
      }
      return $.ui.button(textOf(flat, 'button'), options.id);
    }
    throw new TypeError("h(type, ...): unknown element type '" + type + "'; expected 'text', 'box', 'button', Fragment or a component function");
  }

  Object.defineProperty(globalThis, 'h', {
    value: h, writable: false, enumerable: false, configurable: false
  });
  Object.defineProperty(globalThis, 'Fragment', {
    value: Fragment, writable: false, enumerable: false, configurable: false
  });
})();
