; Comments
(comment) @comment
((comment) @comment.documentation
  (#match? @comment.documentation "^/\\*\\*"))

; Literals
(string) @string
(template_string) @string
(escape_sequence) @string.escape
(regex) @string.special
(number) @number
(true) @boolean
(false) @boolean
(null) @constant
(undefined) @constant
(this) @variable.builtin
(super) @variable.builtin

; Template interpolation delimiters
(template_substitution
  "${" @punctuation.special
  "}" @punctuation.special)

; Keywords
[
  "as"
  "async"
  "await"
  "break"
  "case"
  "catch"
  "class"
  "const"
  "continue"
  "debugger"
  "default"
  "delete"
  "do"
  "else"
  "export"
  "extends"
  "finally"
  "for"
  "from"
  "function"
  "get"
  "if"
  "import"
  "in"
  "instanceof"
  "let"
  "new"
  "of"
  "return"
  "set"
  "static"
  "switch"
  "throw"
  "try"
  "typeof"
  "var"
  "void"
  "while"
  "with"
  "yield"
] @keyword

; Punctuation & operators
[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  "."
  ";"
  ":"
] @punctuation.delimiter

[
  "="
  "=="
  "==="
  "!="
  "!=="
  "+"
  "-"
  "*"
  "/"
  "%"
  "**"
  "&&"
  "||"
  "??"
  "!"
  "?"
  "=>"
  "..."
] @operator
(optional_chain) @operator

; Identifiers & properties
(identifier) @variable
(property_identifier) @property
(shorthand_property_identifier) @property
(shorthand_property_identifier_pattern) @variable
(private_property_identifier) @property

; Parameters
(formal_parameters (identifier) @variable.parameter)
(assignment_pattern left: (identifier) @variable.parameter)
(rest_pattern (identifier) @variable.parameter)
(arrow_function parameter: (identifier) @variable.parameter)

; Classes
(class_declaration name: (identifier) @type.definition)

; Functions & methods
(function_declaration name: (identifier) @function)
(function_expression name: (identifier) @function)
(generator_function_declaration name: (identifier) @function)
(method_definition name: (property_identifier) @function.method)
(call_expression function: (identifier) @function.call)
(call_expression function: (member_expression property: (property_identifier) @function.method))
(new_expression constructor: (identifier) @constructor)
(variable_declarator
  name: (identifier) @function
  value: [(arrow_function) (function_expression)])
(pair
  key: (property_identifier) @function.method
  value: [(arrow_function) (function_expression)])

; JSX tags: native HTML tags (lowercase) vs React components (PascalCase)
(jsx_opening_element
  "<" @tag.delimiter
  name: (identifier) @tag
  ">" @tag.delimiter)
(jsx_closing_element
  "</" @tag.delimiter
  name: (identifier) @tag
  ">" @tag.delimiter)
(jsx_self_closing_element
  "<" @tag.delimiter
  name: (identifier) @tag
  "/>" @tag.delimiter)

; JSX fragments <>...</>
(jsx_opening_element
  "<" @tag.delimiter
  ">" @tag.delimiter)
(jsx_closing_element
  "</" @tag.delimiter
  ">" @tag.delimiter)

; React components starting with an uppercase letter
((jsx_opening_element name: (identifier) @constructor)
  (#match? @constructor "^[A-Z]"))
((jsx_closing_element name: (identifier) @constructor)
  (#match? @constructor "^[A-Z]"))
((jsx_self_closing_element name: (identifier) @constructor)
  (#match? @constructor "^[A-Z]"))

; Namespaced / member React components (e.g. <Modal.Header>)
(jsx_opening_element
  "<" @tag.delimiter
  name: (member_expression
    object: (identifier) @constructor
    property: (property_identifier) @constructor)
  ">" @tag.delimiter)
(jsx_closing_element
  "</" @tag.delimiter
  name: (member_expression
    object: (identifier) @constructor
    property: (property_identifier) @constructor)
  ">" @tag.delimiter)
(jsx_self_closing_element
  "<" @tag.delimiter
  name: (member_expression
    object: (identifier) @constructor
    property: (property_identifier) @constructor)
  "/>" @tag.delimiter)

; JSX attributes / props & expressions
(jsx_attribute (property_identifier) @tag.attribute)
(jsx_expression
  "{" @punctuation.special
  "}" @punctuation.special)
