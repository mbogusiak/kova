(comment) @comment
(string) @string
(template_string) @string
(number) @number
(true) @boolean
(false) @boolean
(null) @constant
(undefined) @constant
[(function_declaration) (class_declaration) (import_statement) (export_statement) (return_statement) (if_statement) (for_statement) (while_statement) (switch_statement) (try_statement) (throw_statement) (lexical_declaration) (variable_declaration)] @keyword
(identifier) @variable
(property_identifier) @property
(call_expression function: (identifier) @function)
(jsx_opening_element name: (identifier) @type)
(jsx_closing_element name: (identifier) @type)
(jsx_self_closing_element name: (identifier) @type)
