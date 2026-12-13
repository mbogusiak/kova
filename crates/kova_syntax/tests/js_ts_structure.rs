//! Unit & integration tests for JS/JSX/TS/TSX structure outline extraction (`KOVA-132`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests abort on invalid fixtures"
)]

use kova_buffer::Buffer;
use kova_syntax::{
    LanguageRegistry, StructureNode, StructureOutline, StructureSymbolKind, SymbolVisibility,
    SyntaxEngine, SyntaxEngineConfig, extract_structure,
};
use kova_theme::SyntaxLanguage;

fn parse_outline(language: SyntaxLanguage, source: &str) -> StructureOutline {
    let registry = LanguageRegistry::builtin().expect("builtin registry");
    let engine =
        SyntaxEngine::new(registry.clone(), SyntaxEngineConfig::default()).expect("engine");
    let snapshot = Buffer::from_text(source).snapshot();
    let tree = engine
        .parse_sync(language, &snapshot, None)
        .expect("parse_sync");
    extract_structure(&tree, &snapshot)
}

fn find_root<'a>(outline: &'a StructureOutline, name: &str) -> &'a StructureNode {
    outline
        .roots
        .iter()
        .find(|n| n.name == name)
        .unwrap_or_else(|| {
            let names: Vec<&str> = outline.roots.iter().map(|n| n.name.as_str()).collect();
            panic!("expected root symbol `{name}`, found {names:?}");
        })
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "single comprehensive TSX fixture verifying all JS/TS structure symbol kinds"
)]
fn extracts_tsx_components_hooks_types_enums_constants_and_classes() {
    let tsx = r#"import React, { forwardRef, memo, useState } from "react";

export interface Props {
  title: string;
  onSelect(id: number): void;
}

export type Status = "pending" | "paid" | "cancelled";

export enum Mode {
  Compact = "compact",
  Expanded = "expanded",
}

export const DEFAULT_CURRENCY = "USD";

const internalConfig = 42;

export function useOrders(status: Status) {
  const [items] = useState<string[]>([]);
  return { items, status };
}

export const useDebouncedValue = <T,>(value: T, delayMs: number): T => {
  return value;
};

export function OrderList({ title }: Props) {
  return <section><h1>{title}</h1></section>;
}

export const OrderCard = ({ title }: Props) => <div className="card">{title}</div>;

export const PaymentCard = React.memo(({ title }: Props) => <article>{title}</article>);

export const AmountInput = forwardRef<HTMLInputElement, Props>(({ title }, ref) => (
  <input ref={ref} aria-label={title} />
));

export const SummaryBadge = memo(function SummaryBadge({ title }: Props) {
  return <span>{title}</span>;
});

function formatPrice(amount: number): string {
  return `${amount}`;
}

export class OrderStore {
  private count: number = 0;

  constructor(initial: number) {
    this.count = initial;
  }

  public addOrder(id: string): void {
    this.count += id.length;
  }
}
"#;

    let outline = parse_outline(SyntaxLanguage::TypeScript, tsx);

    // Interface with members
    let props = find_root(&outline, "Props");
    assert_eq!(props.kind, StructureSymbolKind::Interface);
    assert_eq!(props.visibility, SymbolVisibility::Public);
    assert_eq!(props.selection_point.row, 2);
    assert!(
        props
            .children
            .iter()
            .any(|c| c.name == "title" && c.kind == StructureSymbolKind::Property)
    );
    assert!(
        props
            .children
            .iter()
            .any(|c| c.name == "onSelect" && c.kind == StructureSymbolKind::Method)
    );

    // Type alias
    let status = find_root(&outline, "Status");
    assert_eq!(status.kind, StructureSymbolKind::TypeAlias);
    assert_eq!(status.visibility, SymbolVisibility::Public);
    assert_eq!(status.selection_point.row, 7);

    // Enum with constants
    let mode = find_root(&outline, "Mode");
    assert_eq!(mode.kind, StructureSymbolKind::Enum);
    assert_eq!(mode.visibility, SymbolVisibility::Public);
    assert_eq!(mode.children.len(), 2);
    assert_eq!(mode.children[0].name, "Compact");
    assert_eq!(mode.children[0].kind, StructureSymbolKind::EnumConstant);
    assert_eq!(mode.children[1].name, "Expanded");
    assert_eq!(mode.children[1].kind, StructureSymbolKind::EnumConstant);

    // Exported constant included, non-exported plain constant skipped
    let currency = find_root(&outline, "DEFAULT_CURRENCY");
    assert_eq!(currency.kind, StructureSymbolKind::Property);
    assert_eq!(currency.visibility, SymbolVisibility::Public);
    assert!(
        !outline.roots.iter().any(|n| n.name == "internalConfig"),
        "non-exported plain constant should not clutter top-level structure"
    );

    // Custom hooks
    let use_orders = find_root(&outline, "useOrders");
    assert_eq!(use_orders.kind, StructureSymbolKind::Hook);
    assert_eq!(use_orders.visibility, SymbolVisibility::Public);
    assert_eq!(use_orders.selection_point.row, 18);

    let use_debounced = find_root(&outline, "useDebouncedValue");
    assert_eq!(use_debounced.kind, StructureSymbolKind::Hook);
    assert_eq!(use_debounced.visibility, SymbolVisibility::Public);
    assert_eq!(use_debounced.selection_point.row, 23);

    // React components (function, arrow, React.memo, forwardRef, memo)
    let order_list = find_root(&outline, "OrderList");
    assert_eq!(order_list.kind, StructureSymbolKind::Component);
    assert_eq!(order_list.visibility, SymbolVisibility::Public);
    assert_eq!(order_list.selection_point.row, 27);

    let order_card = find_root(&outline, "OrderCard");
    assert_eq!(order_card.kind, StructureSymbolKind::Component);
    assert_eq!(order_card.visibility, SymbolVisibility::Public);
    assert_eq!(order_card.selection_point.row, 31);

    let payment_card = find_root(&outline, "PaymentCard");
    assert_eq!(payment_card.kind, StructureSymbolKind::Component);
    assert_eq!(payment_card.visibility, SymbolVisibility::Public);

    let amount_input = find_root(&outline, "AmountInput");
    assert_eq!(amount_input.kind, StructureSymbolKind::Component);
    assert_eq!(amount_input.visibility, SymbolVisibility::Public);

    let summary_badge = find_root(&outline, "SummaryBadge");
    assert_eq!(summary_badge.kind, StructureSymbolKind::Component);

    // Plain helper function
    let format_price = find_root(&outline, "formatPrice");
    assert_eq!(format_price.kind, StructureSymbolKind::Function);
    assert_eq!(format_price.visibility, SymbolVisibility::Private);

    // Class with field, constructor, and method
    let store = find_root(&outline, "OrderStore");
    assert_eq!(store.kind, StructureSymbolKind::Class);
    assert_eq!(store.visibility, SymbolVisibility::Public);
    assert!(store.children.iter().any(|c| {
        c.name == "count"
            && c.kind == StructureSymbolKind::Field
            && c.visibility == SymbolVisibility::Private
    }));
    assert!(
        store
            .children
            .iter()
            .any(|c| c.name == "constructor" && c.kind == StructureSymbolKind::Constructor)
    );
    assert!(store.children.iter().any(|c| {
        c.name == "addOrder"
            && c.kind == StructureSymbolKind::Method
            && c.visibility == SymbolVisibility::Public
    }));
}

#[test]
fn extracts_jsx_components_hooks_and_lowercase_jsx_returning_function() {
    let jsx = r"export const useToggle = (initial = false) => [initial];

export const renderBadge = () => <><span>ok</span></>;

export default function CheckoutModal() {
  return <dialog />;
}

class CartHelper {
  total = 0;
  reset() {
    this.total = 0;
  }
}
";

    let outline = parse_outline(SyntaxLanguage::JavaScript, jsx);

    assert_eq!(
        find_root(&outline, "useToggle").kind,
        StructureSymbolKind::Hook
    );
    assert_eq!(
        find_root(&outline, "renderBadge").kind,
        StructureSymbolKind::Component
    );
    let modal = find_root(&outline, "CheckoutModal");
    assert_eq!(modal.kind, StructureSymbolKind::Component);
    assert_eq!(modal.visibility, SymbolVisibility::Public);
    assert_eq!(modal.selection_point.row, 4);

    let helper = find_root(&outline, "CartHelper");
    assert_eq!(helper.kind, StructureSymbolKind::Class);
    assert!(
        helper
            .children
            .iter()
            .any(|c| c.name == "total" && c.kind == StructureSymbolKind::Field)
    );
    assert!(
        helper
            .children
            .iter()
            .any(|c| c.name == "reset" && c.kind == StructureSymbolKind::Method)
    );
}
