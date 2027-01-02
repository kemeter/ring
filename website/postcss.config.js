// postcss-nested is ESM only since version 8: require() returns its namespace.
const postcssNested = require('postcss-nested');

/** @type {import('postcss-load-config').Config} */
const config = {
    plugins: [
        require('autoprefixer'),
        postcssNested.default ?? postcssNested
    ]
}

module.exports = config
