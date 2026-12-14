import { defineConfig } from 'vite';

export default defineConfig({
  build: {
    // Vite 8 reescribe las media queries a sintaxis de rango (`width>=768px`),
    // que el WebKit de macOS anteriores a Safari 16.4 no entiende: Bootstrap
    // pierde todos sus breakpoints y las columnas col-md-* se apilan.
    // Con este objetivo se conservan como `min-width`/`max-width`.
    cssTarget: ['safari13'],
  },
});
