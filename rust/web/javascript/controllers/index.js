// Every Stimulus controller, registered by its name: a new controller gets its import and register line here.

import { application } from "./application"

import AppWakeController from "./app_wake_controller"
application.register("app-wake", AppWakeController)

import ArrowKeysNavigationController from "./arrow_keys_navigation_controller"
application.register("arrow-keys-navigation", ArrowKeysNavigationController)

import AutoDownloadController from "./auto_download_controller"
application.register("auto-download", AutoDownloadController)

import AutofocusController from "./autofocus_controller"
application.register("autofocus", AutofocusController)

import AutowidthInputController from "./autowidth_input_controller"
application.register("autowidth-input", AutowidthInputController)

import Bot__AllocationController from "./bot/allocation_controller"
application.register("bot--allocation", Bot__AllocationController)

import Bot__ChartController from "./bot/chart_controller"
application.register("bot--chart", Bot__ChartController)

import Bot__SellingController from "./bot/selling_controller"
application.register("bot--selling", Bot__SellingController)

import BotsMergeController from "./bots_merge_controller"
application.register("bots-merge", BotsMergeController)
import BotsSplitModalController from "./bots_split_modal_controller"
application.register("bots-split-modal", BotsSplitModalController)

import BotsReorderController from "./bots_reorder_controller"
application.register("bots-reorder", BotsReorderController)

import Broadcast__OnConnectController from "./broadcast/on_connect_controller"
application.register("broadcast--on-connect", Broadcast__OnConnectController)

import ClassToggleController from "./class_toggle_controller"
application.register("class-toggle", ClassToggleController)

import ClipboardController from "./clipboard_controller"
application.register("clipboard", ClipboardController)

import ClockController from "./clock_controller"
application.register("clock", ClockController)

import CoarseSliderController from "./coarse_slider_controller"
application.register("coarse-slider", CoarseSliderController)


import ConvertingController from "./converting_controller"
application.register("converting", ConvertingController)

import CountdownController from "./countdown_controller"
application.register("countdown", CountdownController)

import DonutChartController from "./donut_chart_controller"
application.register("donut-chart", DonutChartController)

import DownloadAllController from "./download_all_controller"
application.register("download-all", DownloadAllController)

import DropdownController from "./dropdown_controller"
application.register("dropdown", DropdownController)

import FilePickerController from "./file_picker_controller"
application.register("file-picker", FilePickerController)

import FlatpickrController from "./flatpickr_controller"
application.register("flatpickr", FlatpickrController)

import Form__CheckboxEnablesController from "./form/checkbox_enables_controller"
application.register("form--checkbox-enables", Form__CheckboxEnablesController)


import Form__Html5ValidationsController from "./form/html5_validations_controller"
application.register("form--html5-validations", Form__Html5ValidationsController)

import Form__LabelAnimationsController from "./form/label_animations_controller"
application.register("form--label-animations", Form__LabelAnimationsController)


import Form__MoveCursorToEndController from "./form/move_cursor_to_end_controller"
application.register("form--move-cursor-to-end", Form__MoveCursorToEndController)

import Form__PasswordMatchController from "./form/password_match_controller"
application.register("form--password-match", Form__PasswordMatchController)

import Form__PasswordStrengthController from "./form/password_strength_controller"
application.register("form--password-strength", Form__PasswordStrengthController)

import Form__PasswordUnmaskController from "./form/password_unmask_controller"
application.register("form--password-unmask", Form__PasswordUnmaskController)

import CurrencySwitchController from "./currency_switch_controller"
application.register("currency-switch", CurrencySwitchController)

import Form__SegmentedFieldController from "./form/segmented_field_controller"
application.register("form--segmented-field", Form__SegmentedFieldController)

import Form__SelectDisplayController from "./form/select_display_controller"
application.register("form--select-display", Form__SelectDisplayController)

import Form__SelectToggleController from "./form/select_toggle_controller"
application.register("form--select-toggle", Form__SelectToggleController)

import Form__SubmitAfterDelayController from "./form/submit_after_delay_controller"
application.register("form--submit-after-delay", Form__SubmitAfterDelayController)

import Form__SubmitController from "./form/submit_controller"
application.register("form--submit", Form__SubmitController)

import HotwireAnimationsController from "./hotwire_animations_controller"
application.register("hotwire-animations", HotwireAnimationsController)

import IndexAllocationController from "./index_allocation_controller"
application.register("index-allocation", IndexAllocationController)

import IndexFilterController from "./index_filter_controller"
application.register("index-filter", IndexFilterController)

import IndexSyncController from "./index_sync_controller"
application.register("index-sync", IndexSyncController)

import LanguagePickerController from "./language_picker_controller"
application.register("language-picker", LanguagePickerController)

import MarqueeController from "./marquee_controller"
application.register("marquee", MarqueeController)

import MenuController from "./menu_controller"
application.register("menu", MenuController)

import MenuMobileController from "./menu_mobile_controller"
application.register("menu-mobile", MenuMobileController)

import Modal__BaseController from "./modal/base_controller"
application.register("modal--base", Modal__BaseController)

import Modal__OpenAndSubmitOnKeyPressController from "./modal/open_and_submit_on_key_press_controller"
application.register("modal--open-and-submit-on-key-press", Modal__OpenAndSubmitOnKeyPressController)

import NestedLinkInButtonController from "./nested_link_in_button_controller"
application.register("nested-link-in-button", NestedLinkInButtonController)

import OrderFilterController from "./order_filter_controller"
application.register("order-filter", OrderFilterController)

import PieChartController from "./pie_chart_controller"
application.register("pie-chart", PieChartController)

import PnlFormatController from "./pnl_format_controller"
application.register("pnl-format", PnlFormatController)

import PnlSparkController from "./pnl_spark_controller"
application.register("pnl-spark", PnlSparkController)

import ProgressBarController from "./progress_bar_controller"
application.register("progress-bar", ProgressBarController)

import FlashStackController from "./flash_stack_controller"
application.register("flash-stack", FlashStackController)

import RevealChromeController from "./reveal_chrome_controller"
application.register("reveal-chrome", RevealChromeController)

import RuleToggleController from "./rule_toggle_controller"
application.register("rule-toggle", RuleToggleController)

import SegmentedController from "./segmented_controller"
application.register("segmented", SegmentedController)

import SchemeController from "./scheme_controller"
application.register("scheme", SchemeController)

import BotsViewController from "./bots_view_controller"
application.register("bots-view", BotsViewController)
import ModeController from "./mode_controller"
application.register("mode", ModeController)

import PixelSceneController from "./pixel_scene_controller"
application.register("pixel-scene", PixelSceneController)

import SheetController from "./sheet_controller"
application.register("sheet", SheetController)

import SliderController from "./slider_controller"
application.register("slider", SliderController)

import TableFitController from "./table_fit_controller"
application.register("table-fit", TableFitController)

import ThreeDotsController from "./three_dots_controller"
application.register("three-dots", ThreeDotsController)

import TickerFoldController from "./ticker_fold_controller"
application.register("ticker-fold", TickerFoldController)
import TitleFitController from "./title_fit_controller"
application.register("title-fit", TitleFitController)

import TickerTooltipsController from "./ticker_tooltips_controller"
application.register("ticker-tooltips", TickerTooltipsController)

import TooltipController from "./tooltip_controller"
application.register("tooltip", TooltipController)

import Tracker__RecordController from "./tracker/record_controller"
application.register("tracker--record", Tracker__RecordController)

import TrackerExportController from "./tracker_export_controller"
application.register("tracker-export", TrackerExportController)

import TurboFrameTriggerController from "./turbo_frame_trigger_controller"
application.register("turbo-frame-trigger", TurboFrameTriggerController)

import WindowDropController from "./window_drop_controller"
application.register("window-drop", WindowDropController)

import ZarazController from "./zaraz_controller"
application.register("zaraz", ZarazController)
