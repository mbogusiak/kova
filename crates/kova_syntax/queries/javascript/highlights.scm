(comment) @comment
(string) @string
(template_string) @string
(number) @number
(true) @boolean
(false) @boolean
(null) @constant
(undefined) @constant
["as" "async" "await" "break" "case" "catch" "class" "const" "continue" "debugger" "default" "delete" "do" "else" "export" "extends" "finally" "for" "from" "function" "get" "if" "import" "in" "instanceof" "let" "new" "of" "return" "set" "static" "switch" "throw" "try" "typeof" "var" "void" "while" "with" "yield"] @keyword
(identifier) @variable
(function_declaration name: (identifier) @function)
(property_identifier) @property
(call_expression function: (identifier) @function)
(jsx_opening_element name: (identifier) @type)
(jsx_closing_element name: (identifier) @type)
(jsx_self_closing_element name: (identifier) @type)
