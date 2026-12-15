export default [{
    languageOptions: {
        globals: {
            global: 'readonly', console: 'readonly',
            TextEncoder: 'readonly', TextDecoder: 'readonly',
        },
    },
    rules: {
        'no-undef': 'error',
        'no-unused-vars': 'error',
        'no-unreachable': 'error',
        'no-dupe-keys': 'error',
        'no-dupe-class-members': 'error',
    },
}];
